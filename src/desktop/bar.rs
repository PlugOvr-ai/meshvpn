//! The bar on a shared screen (`--screen`): the person at the machine sees who is watching, and
//! can make it view only or end it. A plain X window drawn with the server's core font, so it
//! needs nothing installed; always on top while the screen is shared.

use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

const HEIGHT: u16 = 24;
const PAD: i16 = 8;
const BG: u32 = 0xb3261e;
const FG: u32 = 0xffffff;
const BUTTON: u32 = 0x7a1712;

/// What a click on the bar asks for.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Action {
    ToggleViewOnly,
    Disconnect,
}

pub struct Bar {
    win: Window,
    gc: Gcontext,
    button_gc: Gcontext,
    button_text: Gcontext,
    char_w: i16,
    ascent: i16,
    text: String,
    buttons: Vec<(i16, i16, Action, String)>,
    width: u16,
}

/// Only what the core font can show (Latin-1, here ASCII).
fn ascii(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_graphic() || c == ' ' { c } else { '?' })
        .collect()
}

/// The text on the bar for these viewers.
pub fn describe(who: &[String], view_only: bool) -> String {
    let mut names: Vec<&str> = vec![];
    for w in who {
        if !names.contains(&w.as_str()) {
            names.push(w);
        }
    }
    let list = match names.len() {
        0 => "someone".to_string(),
        1..=3 => names.join(", "),
        n => format!("{}, {} and {} more", names[0], names[1], n - 2),
    };
    let verb = if names.len() > 1 { "are" } else { "is" };
    if view_only {
        format!("meshvpn: {list} {verb} watching this screen (view only)")
    } else {
        format!("meshvpn: {list} {verb} watching and controlling this screen")
    }
}

impl Bar {
    pub fn new(conn: &RustConnection, root: Window) -> Result<Self> {
        let font = conn.generate_id()?;
        if conn
            .open_font(font, b"-misc-fixed-bold-r-normal--13-*-*-*-*-*-iso8859-1")?
            .check()
            .is_err()
        {
            conn.open_font(font, b"fixed")?.check()?;
        }
        let info = conn.query_font(font)?.reply()?;
        let char_w = info.max_bounds.character_width.max(5);
        let ascent = info.font_ascent;
        let win = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            root,
            0,
            0,
            1,
            HEIGHT,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .background_pixel(BG)
                .override_redirect(1)
                .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_PRESS),
        )?;
        let gc = conn.generate_id()?;
        conn.create_gc(gc, win, &CreateGCAux::new().foreground(FG).background(BG).font(font))?;
        let button_gc = conn.generate_id()?;
        conn.create_gc(button_gc, win, &CreateGCAux::new().foreground(BUTTON))?;
        let button_text = conn.generate_id()?;
        conn.create_gc(
            button_text,
            win,
            &CreateGCAux::new().foreground(FG).background(BUTTON).font(font),
        )?;
        conn.close_font(font)?;
        Ok(Bar {
            win,
            gc,
            button_gc,
            button_text,
            char_w,
            ascent,
            text: String::new(),
            buttons: vec![],
            width: 1,
        })
    }

    pub fn window(&self) -> Window {
        self.win
    }

    /// Shows the bar with this text, centred at the top of the monitor (x, y, w).
    pub fn show(&mut self, conn: &RustConnection, text: &str, view_only: bool, at: (i16, i16, u16)) -> Result<()> {
        self.text = ascii(text);
        let labels = [
            (
                if view_only { "Allow control" } else { "View only" },
                Action::ToggleViewOnly,
            ),
            ("Disconnect", Action::Disconnect),
        ];
        let cw = self.char_w;
        // Long names must not push the buttons off the screen.
        let buttons: i16 = labels.iter().map(|(l, _)| l.len() as i16 * cw + 3 * PAD).sum();
        let room = (at.2.max(200).min(i16::MAX as u16) as i16 - buttons - 3 * PAD).max(0) / cw.max(1);
        self.text.truncate(room as usize);
        let mut x = PAD + self.text.len() as i16 * cw + 2 * PAD;
        self.buttons.clear();
        for (label, action) in labels {
            let w = label.len() as i16 * cw + 2 * PAD;
            self.buttons.push((x, w, action, label.to_string()));
            x += w + PAD;
        }
        self.width = (x as u16).min(at.2.max(200));
        let left = at.0 + (at.2.saturating_sub(self.width) / 2) as i16;
        conn.configure_window(
            self.win,
            &ConfigureWindowAux::new()
                .x(left as i32)
                .y(at.1 as i32)
                .width(self.width as u32)
                .height(HEIGHT as u32)
                .stack_mode(StackMode::ABOVE),
        )?;
        conn.map_window(self.win)?;
        let places: Vec<String> = self
            .buttons
            .iter()
            .map(|(x, w, _, l)| format!("{l} at {},{} {}x{}", left + x, at.1 + 3, w, HEIGHT - 6))
            .collect();
        tracing::info!("bar on the screen: {:?}; {}", self.text, places.join("; "));
        self.draw(conn)
    }

    pub fn raise(&self, conn: &RustConnection) -> Result<()> {
        conn.configure_window(self.win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
        Ok(())
    }

    pub fn draw(&self, conn: &RustConnection) -> Result<()> {
        conn.clear_area(false, self.win, 0, 0, 0, 0)?;
        let base = (HEIGHT as i16 + self.ascent) / 2 - 1;
        conn.image_text8(self.win, self.gc, PAD, base, self.text.as_bytes())?;
        for (x, w, _, label) in &self.buttons {
            conn.poly_fill_rectangle(
                self.win,
                self.button_gc,
                &[Rectangle {
                    x: *x,
                    y: 3,
                    width: *w as u16,
                    height: HEIGHT - 6,
                }],
            )?;
            conn.image_text8(self.win, self.button_text, x + PAD, base, label.as_bytes())?;
        }
        conn.flush()?;
        Ok(())
    }

    /// The button at x on the bar, if any.
    pub fn click(&self, x: i16) -> Option<Action> {
        self.buttons
            .iter()
            .find(|(bx, w, _, _)| x >= *bx && x < bx + w)
            .map(|(_, _, a, _)| *a)
    }

    pub fn destroy(self, conn: &RustConnection) {
        let _ = conn.destroy_window(self.win);
        let _ = conn.free_gc(self.gc);
        let _ = conn.free_gc(self.button_gc);
        let _ = conn.free_gc(self.button_text);
        let _ = conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_text() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            describe(&s(&["anna@laptop"]), false),
            "meshvpn: anna@laptop is watching and controlling this screen"
        );
        assert_eq!(
            describe(&s(&["anna@laptop", "anna@laptop", "bob@pc"]), true),
            "meshvpn: anna@laptop, bob@pc are watching this screen (view only)"
        );
        assert_eq!(
            describe(&s(&["a", "b", "c", "d", "e"]), false),
            "meshvpn: a, b and 3 more are watching and controlling this screen"
        );
        assert_eq!(ascii("jörg@pc"), "j?rg@pc");
    }
}
