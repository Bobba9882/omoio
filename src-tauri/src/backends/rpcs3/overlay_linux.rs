//! Putting the game picture inside Omoio's window on Linux, through X11.
//!
//! XWayland windows are X11 windows, so this also serves a Wayland desktop
//! running Omoio through XWayland. A native Wayland window cannot be placed
//! or owned, and nothing here pretends otherwise: each call finds no X11
//! window and leaves the game in its own window.
//!
//! RPCS3, Cemu, Dolphin and Azahar stay their own processes, as they must.
//! What changes is where the game's window sits: its frame is dropped, Omoio
//! is named its transient owner, and it is parked exactly over the content
//! area below the bar, as `overlay.rs` does on Windows. Everything is asked
//! of window managers with the EWMH messages they already answer; the few
//! calls that change a window directly are used when no window manager owns
//! the screen, as in tests.
//!

use std::sync::atomic::{AtomicBool, Ordering};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt, EventMask, InputFocus, MapState, PropMode,
    StackMode, Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

struct X {
    conn: RustConnection,
    root: Window,
}

/// Whether an X11 display can be reached, so a game's window can be placed.
pub fn available() -> bool {
    X::open().is_some()
}

impl X {
    fn open() -> Option<Self> {
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        Some(Self { conn, root })
    }

    fn atom(&self, name: &[u8]) -> Option<Atom> {
        self.conn.intern_atom(false, name).ok()?.reply().ok().map(|reply| reply.atom)
    }

    fn get_u32s(
        &self,
        window: Window,
        property: impl Into<Atom>,
        kind: impl Into<Atom>,
        long_length: u32,
    ) -> Option<Vec<u32>> {
        let reply =
            self.conn.get_property(false, window, property, kind, 0, long_length).ok()?.reply().ok()?;
        if reply.type_ == 0 {
            return None;
        }
        reply.value32().map(|values| values.collect())
    }

    fn get_text(&self, window: Window, property: Atom) -> Option<String> {
        let reply = self.conn.get_property(false, window, property, AtomEnum::ANY, 0, 1024).ok()?.reply().ok()?;
        if reply.type_ == 0 || reply.value.is_empty() {
            return None;
        }
        Some(String::from_utf8_lossy(&reply.value).trim_end_matches('\0').to_string())
    }

    fn title(&self, window: Window) -> String {
        self.atom(b"_NET_WM_NAME")
            .and_then(|atom| self.get_text(window, atom))
            .or_else(|| self.get_text(window, AtomEnum::WM_NAME.into()))
            .unwrap_or_default()
    }

    fn pid(&self, window: Window) -> u32 {
        self.atom(b"_NET_WM_PID")
            .and_then(|atom| self.get_u32s(window, atom, AtomEnum::CARDINAL, 1))
            .and_then(|values| values.first().copied())
            .unwrap_or(0)
    }

    fn has_window_manager(&self) -> bool {
        self.atom(b"_NET_SUPPORTING_WM_CHECK")
            .and_then(|atom| self.get_u32s(self.root, atom, AtomEnum::WINDOW, 1))
            .is_some_and(|values| values.first().is_some_and(|&window| window != 0))
    }

    fn visible(&self, window: Window) -> bool {
        self.conn
            .get_window_attributes(window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|attributes| attributes.map_state == MapState::VIEWABLE)
    }

    fn exists(&self, window: Window) -> bool {
        self.conn.get_window_attributes(window).ok().and_then(|cookie| cookie.reply().ok()).is_some()
    }

    /// A window's place on the screen, in root coordinates, and its size
    /// without the frame.
    fn geometry(&self, window: Window) -> Option<(i32, i32, u32, u32)> {
        let geometry = self.conn.get_geometry(window).ok()?.reply().ok()?;
        let moved =
            self.conn.translate_coordinates(window, self.root, 0, 0).ok()?.reply().ok()?;
        Some((moved.dst_x as i32, moved.dst_y as i32, geometry.width as u32, geometry.height as u32))
    }

    /// The top-level window this one belongs to: itself under no window
    /// manager, or the frame a window manager reparented it into.
    fn top_level(&self, mut window: Window) -> Window {
        for _ in 0..16 {
            let Ok(cookie) = self.conn.query_tree(window) else { break };
            let Ok(tree) = cookie.reply() else { break };
            if tree.parent == 0 || tree.parent == self.root {
                break;
            }
            window = tree.parent;
        }
        window
    }

    /// Every window below the root, frames included, to a small depth.
    fn all_windows(&self) -> Vec<Window> {
        let mut found = Vec::new();
        let mut pending = vec![self.root];
        while let Some(window) = pending.pop() {
            if let Ok(cookie) = self.conn.query_tree(window) {
                if let Ok(tree) = cookie.reply() {
                    for child in tree.children {
                        found.push(child);
                        if found.len() < 512 && child != self.root {
                            pending.push(child);
                        }
                    }
                }
            }
        }
        found
    }

    /// The windows a window manager calls clients, which are the emulator's
    /// own under a reparenting manager; every window when none says.
    fn client_list(&self) -> Vec<Window> {
        let listed = self
            .atom(b"_NET_CLIENT_LIST")
            .and_then(|atom| self.get_u32s(self.root, atom, AtomEnum::WINDOW, 4096))
            .unwrap_or_default();
        if listed.is_empty() {
            self.all_windows()
        } else {
            listed
        }
    }

    /// Whether `window` lies under `other` by the stacking order of the
    /// root's children, from bottom to top. Both are taken to their
    /// top-level window, as a window manager's frame is what is stacked.
    fn is_under(&self, window: Window, other: Window) -> bool {
        let Ok(cookie) = self.conn.query_tree(self.root) else { return false };
        let Ok(tree) = cookie.reply() else { return false };
        let at = |wanted: Window| tree.children.iter().position(|&child| child == wanted);
        let (window, other) = (self.top_level(window), self.top_level(other));
        matches!((at(window), at(other)), (Some(window), Some(other)) if window < other)
    }

    fn has_owner(&self, window: Window) -> bool {
        self.get_u32s(window, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 1)
            .is_some_and(|values| values.first().is_some_and(|&owner| owner != 0))
    }

    fn send(&self, window: Window, kind: Atom, data: [u32; 5]) {
        let message = ClientMessageEvent::new(32, window, kind, data);
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = self.conn.send_event(false, self.root, mask, message);
    }

    fn restack(&self, window: Window, sibling: Window, mode: StackMode) {
        if self.has_window_manager() {
            if let Some(atom) = self.atom(b"_NET_RESTACK_WINDOW") {
                self.send(window, atom, [2, sibling, u32::from(mode), 0, 0]);
                let _ = self.conn.flush();
                return;
            }
        }
        let aux = ConfigureWindowAux::new().sibling(sibling).stack_mode(mode);
        let _ = self.conn.configure_window(window, &aux);
        let _ = self.conn.flush();
    }

    fn active_window(&self) -> Window {
        if let Some(atom) = self.atom(b"_NET_ACTIVE_WINDOW") {
            if let Some(values) = self.get_u32s(self.root, atom, AtomEnum::WINDOW, 1) {
                if let Some(&window) = values.first().filter(|&&window| window != 0) {
                    return window;
                }
            }
        }
        self.conn
            .get_input_focus()
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.focus)
            .filter(|&focus| focus != 0 && focus != 1)
            .unwrap_or(0)
    }
}

fn window_is_off_screen(x: &X, window: Window) -> bool {
    x.geometry(window).is_some_and(|(left, top, _, _)| left <= -30000 && top <= -30000)
}

/// The emulator's game window for a given process. Called on a timer while
/// the game boots, because the window only appears once it has something to
/// show. Dialogs have an owner, and the emulator's other windows have titles
/// `is_game` turns down.
pub fn find_window(pid: u32, is_game: &dyn Fn(&str) -> bool) -> Option<isize> {
    let x = X::open()?;
    let windows = x.client_list();
    windows
        .into_iter()
        .rev()
        .find(|&window| {
            x.pid(window) == pid && !x.has_owner(window) && x.visible(window) && is_game(&x.title(window))
        })
        .map(|window| window as isize)
}

/// Whether the process has a game window with nobody to play in it: one that
/// shows, or one left behind a Big Picture that hid it, when the emulator
/// shows no window of its own.
#[allow(dead_code)]
pub fn has_game_window(pid: u32, is_game: &dyn Fn(&str) -> bool) -> bool {
    let Some(x) = X::open() else { return false };
    let windows: Vec<(bool, bool)> = x
        .client_list()
        .into_iter()
        .filter(|&window| x.pid(window) == pid && !x.has_owner(window))
        .map(|window| {
            let in_sight = !window_is_off_screen(&x, window);
            (is_game(&x.title(window)), x.visible(window) && in_sight)
        })
        .collect();
    game_among(&windows)
}

/// `has_game_window` by whether each window is called like the game's, and
/// whether it shows.
fn game_among(windows: &[(bool, bool)]) -> bool {
    let nothing_shows = !windows.iter().any(|&(_, shows)| shows);
    windows.iter().any(|&(game, shows)| game && (shows || nothing_shows))
}

/// Takes the frame off the game window and makes Omoio its transient owner,
/// so it rides above Omoio and stays off the taskbar, as `attach` does on
/// Windows.
pub fn attach(game: isize, host: isize) {
    let Some(x) = X::open() else { return };
    let (game, host) = (game as Window, host as Window);
    if let Some(motif) = x.atom(b"_MOTIF_WM_HINTS") {
        // MWM_HINTS_DECORATIONS = 2, no decorations: no caption, no frame.
        let _ = x.conn.change_property32(PropMode::REPLACE, game, motif, motif, &[2, 0, 0, 0, 0]);
    }
    let _ = x.conn.change_property32(
        PropMode::REPLACE,
        game,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[host],
    );
    if x.has_window_manager() {
        if let (Some(state), Some(taskbar), Some(pager)) = (
            x.atom(b"_NET_WM_STATE"),
            x.atom(b"_NET_WM_STATE_SKIP_TASKBAR"),
            x.atom(b"_NET_WM_STATE_SKIP_PAGER"),
        ) {
            // _NET_WM_STATE_ADD = 1, source indication 2 (a pager).
            let message = ClientMessageEvent::new(32, game, state, [1, taskbar, pager, 2, 0]);
            let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
            let _ = x.conn.send_event(false, x.root, mask, message);
        }
    }
    let _ = x.conn.sync();
}

fn is_attached(x: &X, game: Window, host: Window) -> bool {
    let owned = x
        .get_u32s(game, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 1)
        .is_some_and(|values| values.first() == Some(&(host as u32)));
    let undecorated = x
        .atom(b"_MOTIF_WM_HINTS")
        .and_then(|motif| x.get_u32s(game, motif, motif, 5))
        .is_some_and(|hints| hints.len() >= 3 && hints[0] & 2 != 0 && hints[2] == 0);
    owned && undecorated
}

/// Takes the game window back if it slipped out of Omoio's: an emulator
/// puts its frame back when the game leaves its own fullscreen.
pub fn keep(game: isize, host: isize) {
    let Some(x) = X::open() else { return };
    let (game, host) = (game as Window, host as Window);
    if !is_attached(&x, game, host) {
        attach(game as isize, host as isize);
    }
}

/// Puts the game's window back over Omoio's when it lies under it, and says
/// whether it did. A window manager keeps a transient window over its parent
/// once both are mapped; this is for when it didn't, and for no manager.
pub fn keep_over(game: isize, host: isize) -> bool {
    let Some(x) = X::open() else { return false };
    let (game, host) = (game as Window, host as Window);
    if !x.exists(game) || !x.exists(host) || !x.is_under(game, host) {
        return false;
    }
    x.restack(game, host, StackMode::ABOVE);
    let _ = x.conn.sync();
    x.is_under(host, game)
}

/// Whether the window is still there.
pub fn exists(game: isize) -> bool {
    X::open().is_some_and(|x| x.exists(game as Window))
}

/// Puts one of Omoio's windows right behind `front`, another program's.
pub fn put_behind(window: isize, front: isize) {
    let Some(x) = X::open() else { return };
    let (window, front) = (window as Window, front as Window);
    x.restack(window, front, StackMode::BELOW);
}

/// Whether a menu above everything over the `game` covers `front`, another
/// program's window. A normal window on the same screen can cover it; an
/// off-screen, missing or owned window (a dialog or menu) cannot.
pub fn can_be_covered(front: isize, game: Option<isize>) -> bool {
    let Some(x) = X::open() else { return false };
    let front = front as Window;
    if front == 0 || !x.exists(front) || x.has_owner(front) || window_is_off_screen(&x, front) {
        return false;
    }
    game.is_none_or(|game| x.exists(game as Window) && !window_is_off_screen(&x, game as Window))
}

/// Whether the game or Omoio is the window being used.
pub fn ours_has_focus(game: isize, host: isize) -> bool {
    let Some(x) = X::open() else { return false };
    let front = x.active_window();
    if front == 0 {
        return false;
    }
    let front = x.top_level(front);
    front == x.top_level(game as Window) || front == x.top_level(host as Window)
}

/// Takes the game picture off the screen without touching the game.
pub fn hide(game: isize) {
    let Some(x) = X::open() else { return };
    let _ = x.conn.unmap_window(game as Window);
    let _ = x.conn.sync();
}

/// Puts the game picture back. With `activate` it takes the keyboard as
/// well.
pub fn show(game: isize, activate: bool) {
    let Some(x) = X::open() else { return };
    let _ = x.conn.map_window(game as Window);
    let _ = x.conn.sync();
    if activate {
        focus(game);
    }
}

/// Gives the game the keyboard, and with it the pad.
pub fn focus(game: isize) {
    bring_to_front(game);
}

/// Puts `window` in front, and says whether it is in front afterwards.
pub fn bring_to_front(window: isize) -> bool {
    let Some(x) = X::open() else { return false };
    let window = window as Window;
    if x.has_window_manager() {
        if let Some(atom) = x.atom(b"_NET_ACTIVE_WINDOW") {
            // Source indication 2 (a pager) and no timestamp.
            x.send(window, atom, [2, x11rb::CURRENT_TIME, 0, 0, 0]);
        }
    } else {
        let _ = x.conn.set_input_focus(InputFocus::POINTER_ROOT, window, x11rb::CURRENT_TIME);
    }
    let _ = x.conn.sync();
    let front = x.active_window();
    front == window || x.top_level(front) == x.top_level(window)
}

/// Whether a button of the mouse is down now, whichever hand it is set for.
pub fn mouse_down() -> bool {
    let Some(x) = X::open() else { return false };
    x.conn
        .query_pointer(x.root)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some_and(|pointer| u16::from(pointer.mask) & ((1 << 8) | (1 << 10)) != 0)
}

/// The window in front, or 0 for none.
pub fn front() -> isize {
    X::open().map_or(0, |x| x.active_window() as isize)
}

/// The process a window belongs to, 0 for none.
pub fn process_of(window: isize) -> u32 {
    X::open().map_or(0, |x| x.pid(window as Window))
}

/// Whether another window owns this one, as a program owns its dialogs and
/// messages.
pub fn has_owner(window: isize) -> bool {
    X::open().is_some_and(|x| x.has_owner(window as Window))
}

/// Whether the window can be used. X11 has no disabled window; one that is
/// gone cannot be used.
pub fn enabled(window: isize) -> bool {
    exists(window)
}

/// Whether the window sits where Omoio puts an emulator's windows it works
/// in out of sight, at -32000 (backends/qt.rs, `out_of_sight`), or past it.
pub fn off_screen(window: isize) -> bool {
    X::open().is_some_and(|x| window_is_off_screen(&x, window as Window))
}

/// Whether the window in front belongs to one of these processes.
pub fn front_belongs_to(processes: &[u32]) -> bool {
    let Some(x) = X::open() else { return false };
    let front = x.active_window();
    if front == 0 {
        return false;
    }
    processes.contains(&x.pid(front))
}

/// Moves and resizes the game's window to cover the content area. The
/// geometry is in root coordinates, without the frame, as `under_the_bar`
/// gives it.
pub fn place(game: isize, x: i32, y: i32, width: i32, height: i32) {
    if width <= 0 || height <= 0 {
        return;
    }
    let Some(conn) = X::open() else { return };
    let window = game as Window;
    let here = conn.geometry(window);
    if here == Some((x, y, width as u32, height as u32)) {
        return;
    }
    if conn.has_window_manager() {
        if let Some(atom) = conn.atom(b"_NET_MOVERESIZE_WINDOW") {
            // Static gravity, all four values present, source 2 (a pager).
            let flags = 10 | (0xF << 8) | (2 << 12);
            conn.send(window, atom, [flags, x as u32, y as u32, width as u32, height as u32]);
            let _ = conn.conn.sync();
            return;
        }
    }
    let aux = ConfigureWindowAux::new()
        .x(x)
        .y(y)
        .width(width as u32)
        .height(height as u32);
    let _ = conn.conn.configure_window(window, &aux);
    let _ = conn.conn.sync();
}

/// Whether F11 was pressed since this was last asked, for leaving a game
/// that fills the screen. Read from the X11 keyboard, because the game holds
/// the keyboard and Omoio never sees the key itself.
pub fn fullscreen_key_pressed() -> bool {
    static LAST_DOWN: AtomicBool = AtomicBool::new(false);
    let down = f11_down();
    let was = LAST_DOWN.swap(down, Ordering::Relaxed);
    down && !was
}

/// Which of these X11 keysyms are held now, in the same order. Nothing is
/// held when no X11 display can be reached.
pub fn keys_down(keysyms: &[u32]) -> Vec<bool> {
    let none = || vec![false; keysyms.len()];
    let Some(x) = X::open() else { return none() };
    let setup = x.conn.setup();
    let first = setup.min_keycode;
    let count = setup.max_keycode.wrapping_sub(first).wrapping_add(1);
    let Some(mapping) =
        x.conn.get_keyboard_mapping(first, count).ok().and_then(|cookie| cookie.reply().ok())
    else {
        return none();
    };
    let per = usize::from(mapping.keysyms_per_keycode.max(1));
    let mut codes: Vec<Vec<u8>> = vec![Vec::new(); keysyms.len()];
    for (at, chunk) in mapping.keysyms.chunks(per).enumerate() {
        for (index, keysym) in keysyms.iter().enumerate() {
            if chunk.contains(keysym) {
                codes[index].push(first.wrapping_add(at as u8));
            }
        }
    }
    let Some(keys) = x.conn.query_keymap().ok().and_then(|cookie| cookie.reply().ok()) else {
        return none();
    };
    codes
        .iter()
        .map(|codes| {
            codes.iter().any(|&code| {
                let index = usize::from(code / 8);
                let bit = usize::from(code % 8);
                keys.keys.get(index).is_some_and(|byte| byte & (1 << bit) != 0)
            })
        })
        .collect()
}

fn f11_down() -> bool {
    keys_down(&[0xffc8]).first().copied().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};
    use x11rb::COPY_FROM_PARENT;

    fn window(conn: &RustConnection, root: Window, name: &str, pid: u32) -> Window {
        let window = conn.generate_id().unwrap();
        let aux = CreateWindowAux::new().background_pixel(0);
        conn.create_window(
            COPY_FROM_PARENT as u8,
            window,
            root,
            0,
            0,
            100,
            100,
            0,
            WindowClass::INPUT_OUTPUT,
            COPY_FROM_PARENT,
            &aux,
        )
        .unwrap();
        let _ = conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME, AtomEnum::STRING, name.as_bytes());
        let _ = conn.change_property32(
            PropMode::REPLACE,
            window,
            conn.intern_atom(false, b"_NET_WM_PID").unwrap().reply().unwrap().atom,
            AtomEnum::CARDINAL,
            &[pid],
        );
        conn.map_window(window).unwrap();
        window
    }

    fn ready(x: &X) {
        x.conn.sync().unwrap();
    }

    #[test]
    fn a_game_window_is_found_and_moved_into_its_place() {
        let Some(x) = X::open() else { return };
        let _ = x.conn.sync();
        if x.has_window_manager() {
            // A real window manager moves windows asynchronously; these
            // assertions are for the bare X server Xvfb gives the tests.
            return;
        }
        let pid = std::process::id();
        let host = window(&x.conn, x.root, "Omoio test host", pid);
        let name = format!("Omoio test game {}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        let game = window(&x.conn, x.root, &name, pid);
        ready(&x);
        assert_eq!(find_window(pid, &|title| title == name), Some(game as isize));
        assert_eq!(process_of(game as isize), pid);

        attach(game as isize, host as isize);
        let owned = x.get_u32s(game, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 1);
        assert_eq!(owned.as_deref(), Some(&[host][..]));
        assert!(is_attached(&x, game, host), "owner and no frame");

        place(game as isize, 12, 34, 320, 200);
        assert_eq!(x.geometry(game), Some((12, 34, 320, 200)));

        hide(game as isize);
        assert!(!x.visible(game), "hidden");
        show(game as isize, false);
        assert!(x.visible(game), "shown again");

        // Put Omoio above the game, then ask for the game back over it.
        x.conn.configure_window(host, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE)).unwrap();
        ready(&x);
        assert!(keep_over(game as isize, host as isize), "lifted over Omoio");
        assert!(x.is_under(host, game), "Omoio is under the game again");

        for window in [host, game] {
            let _ = x.conn.destroy_window(window);
        }
        ready(&x);
    }

    #[test]
    fn only_an_ordinary_window_over_the_game_can_be_covered() {
        assert!(game_among(&[(true, true), (false, false)]));
        assert!(game_among(&[(false, false), (true, false)]), "left behind Big Picture");
        assert!(!game_among(&[(false, true), (true, false)]), "the emulator is open with no game in it");
        assert!(!game_among(&[(false, true)]) && !game_among(&[]));
    }
}
