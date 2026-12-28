//! The caption and ink planes are fully click-through. Only a separate, small
//! InputOnly window over the Freefall mark can be dragged. It never takes focus.
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tiny_skia::{FillRule, Pixmap, Transform};
use tokio::sync::watch;
use x11rb::{
    connection::Connection,
    protocol::{Event, xproto::*},
    wrapper::ConnectionExt as _,
};

use super::X11Overlay;
use crate::{
    backend::x11::{Layout, Output, Rect},
    brand,
    config::default_config_dir,
    ink::{Color, TextBlock, rounded_rect_path},
    renderer::StatusKind,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Placement {
    Top,
    #[default]
    Bottom,
    // Normalized coordinates in thousandths, relative to the chosen output.
    Custom(u16, u16),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Preferences {
    pub visible: bool,
    pub auto_hide: bool,
    pub output: Option<String>,
    pub placement: Placement,
    pub size: u8,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            visible: true,
            auto_hide: true,
            output: None,
            placement: Placement::Bottom,
            size: 17,
        }
    }
}

impl Preferences {
    fn path() -> Result<PathBuf> {
        Ok(default_config_dir()
            .context("Missing configuration directory")?
            .join("freefall/replies.json"))
    }

    pub fn load() -> Self {
        Self::path()
            .ok()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path()?;
        let dir = path.parent().context("Missing preferences directory")?;
        std::fs::create_dir_all(dir)?;
        let file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&file, self)?;
        file.persist(path)?;
        Ok(())
    }

    fn target<'a>(&self, layout: &'a Layout, pointer: (i32, i32)) -> &'a Output {
        layout
            .regions
            .iter()
            .find(|o| match &self.output {
                Some(name) => o.name == *name,
                None => o.rect.contains(pointer),
            })
            .unwrap_or(&layout.regions[0])
    }
}

const WIDTH: i32 = 496;
const HEIGHT: i32 = 284;
const HANDLE: i32 = 42;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Position {
    origin: (i32, i32),
    logo: (i32, i32),
    above: bool,
}

impl Position {
    fn new(rect: Rect, placement: Placement, size: (i32, i32)) -> Result<Self> {
        let (w, h) = (rect.width as i32, rect.height as i32);
        let (bw, bh) = size;
        ensure!(w >= bw && h >= bh, "Reply is larger than the display");
        let (cx, cy) = match placement {
            Placement::Top => (w / 2, 78),
            Placement::Bottom => (w / 2, h - bh - 24),
            Placement::Custom(x, y) => (
                w * i32::from(x.min(1000)) / 1000,
                h * i32::from(y.min(1000)) / 1000,
            ),
        };
        let above = matches!(placement, Placement::Custom(..)) && cy > h - bh + 30;
        let offset = if above { bh - 54 } else { 30 };
        // Move the text toward the inside near an edge, keeping the mark under
        // the pointer. Even a long line must stay on this one physical monitor.
        let x = cx.clamp(52, w - 52);
        let y = cy.clamp(offset, h - bh + offset);
        Ok(Self {
            origin: (rect.x + (x - bw / 2).clamp(0, w - bw), rect.y + y - offset),
            logo: (rect.x + x, rect.y + y),
            above,
        })
    }
}

fn pill(image: &mut Pixmap, rect: (i32, i32, i32, i32), radius: f32, color: Color) {
    let (x, y, w, h) = rect;
    if let Some(path) = rounded_rect_path(x as f32, y as f32, w as f32, h as f32, radius) {
        image.fill_path(
            &path,
            &color.paint(),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

fn surface(image: &mut Pixmap, rect: (i32, i32, i32, i32), radius: f32, color: Color) {
    let (x, y, w, h) = rect;
    for i in 1..=6 {
        pill(
            image,
            (x - i, y - i + 2, w + 2 * i, h + 2 * i),
            radius + i as f32,
            Color(0.01, 0.03, 0.08, 0.032),
        );
    }
    pill(image, rect, radius, color);
}

// Limit shaping work and bubble height, leaving the complete response in Log.
fn fit(text: &str, badge: Badge, size: u8, width: i32, height: i32) -> Result<TextBlock> {
    let shape = |s: &str, width| {
        TextBlock::caption(
            s,
            size.clamp(14, 23).into(),
            width,
            matches!(badge, Badge::Reply(_)),
        )
    };
    let end = text.char_indices().nth(1024).map_or(text.len(), |(n, _)| n);
    if end == text.len() {
        let block = shape(text, width)?;
        if block.height <= height {
            // Balance short multi-line messages instead of leaving a single
            // trailing word on a wide bubble. Preserve explicit line breaks.
            if (2..=4).contains(&block.line_count()) && !text.contains('\n') {
                for percent in [60, 70, 80, 90] {
                    let candidate = shape(text, width * percent / 100)?;
                    if candidate.line_count() == block.line_count()
                        && candidate.scale() == block.scale()
                        && candidate.height <= height
                    {
                        return Ok(candidate);
                    }
                }
            }
            return Ok(block);
        }
    }
    let mut boundaries: Vec<_> = text[..end].char_indices().map(|(n, _)| n).collect();
    boundaries.push(end);
    let (mut low, mut high) = (0, boundaries.len());
    let mut best = shape("…", width)?;
    while low < high {
        let mid = (low + high) / 2;
        let candidate = shape(&format!("{}…", text[..boundaries[mid]].trim_end()), width)?;
        if candidate.height <= height {
            best = candidate;
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    Ok(best)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Badge {
    Reply(&'static str),
    Checking,
    Blocked,
}

impl Badge {
    fn style(self) -> (&'static str, Color) {
        match self {
            Self::Reply(name) => (name, Color(0.03, 0.57, 0.87, 1.)),
            Self::Checking => ("Skydive", Color(0.91, 0.59, 0.05, 1.)),
            Self::Blocked => ("Safety", Color(0.88, 0.18, 0.27, 1.)),
        }
    }
}

struct Card {
    message: TextBlock,
    status: TextBlock,
    dot: Color,
    mark: Pixmap,
    size: (i32, i32),
}

impl Card {
    fn new(text: &str, badge: Badge, font: u8, rect: Rect) -> Result<Self> {
        let (w, h) = (WIDTH.min(rect.width as i32), HEIGHT.min(rect.height as i32));
        ensure!(w >= 120 && h >= 160, "Display too small for a reply");
        let message = fit(text, badge, font, w - 52, h - 130)?;
        let (name, dot) = badge.style();
        let status = TextBlock::new(name, 12.0, 84)?;
        let mark = image::load_from_memory(brand::ICON)?
            .resize_exact(28, 28, image::imageops::FilterType::Lanczos3)
            .into_rgba8();
        let mut mark = Pixmap::from_vec(
            mark.into_raw(),
            tiny_skia::IntSize::from_wh(28, 28).unwrap(),
        )
        .unwrap();
        for pixel in mark.data_mut().as_chunks_mut::<4>().0 {
            let a = u16::from(pixel[3]);
            for c in &mut pixel[..3] {
                *c = ((u16::from(*c) * a + 127) / 255) as u8;
            }
        }
        let size = ((message.width + 52).clamp(120, w), message.height + 130);
        Ok(Self {
            message,
            status,
            dot,
            mark,
            size,
        })
    }

    fn paint(&mut self, pos: Position, expanded: bool) -> Result<Pixmap> {
        let (w, h) = self.size;
        let mut image = Pixmap::new(w as u32, h as u32).context("Cannot allocate caption")?;
        let (x, y) = (pos.logo.0 - pos.origin.0, pos.logo.1 - pos.origin.1);
        let white = Color(0.98, 0.99, 1., 0.99);
        let dark = Color(0.035, 0.046, 0.075, 0.97);
        surface(&mut image, (x - 21, y - 21, 42, 42), 21., white);
        pill(
            &mut image,
            (x - 19, y - 19, 38, 38),
            19.,
            Color(0.87, 0.94, 1., 1.),
        );
        image.draw_pixmap(
            x - 14,
            y - 14,
            self.mark.as_ref(),
            &Default::default(),
            Transform::identity(),
            None,
        );
        if expanded {
            let sw = self.status.width + 31;
            let sx = x - sw / 2;
            surface(&mut image, (sx, y + 17, sw, 22), 11., white);
            pill(&mut image, (sx + 9, y + 25, 6, 6), 3., self.dot);
            self.status.draw(&mut image, sx + 20, y + 20, dark);
            let bw = self.message.width + 32;
            let bh = self.message.height + 20;
            let bx = (w - bw) / 2;
            let by = if pos.above { y - 34 - bh } else { y + 52 };
            let radius = (bh as f32 * 0.5).min(21.);
            surface(
                &mut image,
                (bx - 1, by - 1, bw + 2, bh + 2),
                radius + 1.,
                Color(1., 1., 1., 0.25),
            );
            pill(&mut image, (bx, by, bw, bh), radius, dark);
            self.message.draw(&mut image, bx + 16, by + 10, white);
        }
        Ok(image)
    }
}

struct View {
    overlay: X11Overlay,
    handle: u32,
    card: Card,
    pos: Position,
    expanded: bool,
    hovered: bool,
    drag: Option<((i32, i32), (i32, i32))>,
}

impl View {
    fn open(mut card: Card, pos: Position, expanded: bool) -> Result<Self> {
        let mut overlay = X11Overlay::open(pos.origin, (card.size.0 as u32, card.size.1 as u32))?;
        let c = &overlay.conn;
        let root = c.query_tree(overlay.window)?.reply()?.root;
        c.change_property8(
            PropMode::REPLACE,
            overlay.window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"Freefall reply",
        )?
        .check()?;
        let handle = c.generate_id()?;
        let attrs = CreateWindowAux::new().override_redirect(1).event_mask(
            EventMask::ENTER_WINDOW
                | EventMask::LEAVE_WINDOW
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::BUTTON1_MOTION,
        );
        c.create_window(
            0,
            handle,
            root,
            (pos.logo.0 - HANDLE / 2) as i16,
            (pos.logo.1 - HANDLE / 2) as i16,
            HANDLE as u16,
            HANDLE as u16,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &attrs,
        )?
        .check()?;
        c.change_property8(
            PropMode::REPLACE,
            handle,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"Freefall reply handle",
        )?
        .check()?;
        c.change_property8(
            PropMode::REPLACE,
            handle,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"\0freefall-bar\0",
        )?
        .check()?;
        overlay.present(card.paint(pos, expanded)?.data_mut())?;
        overlay.conn.map_window(handle)?.check()?;
        Ok(Self {
            overlay,
            handle,
            card,
            pos,
            expanded,
            hovered: false,
            drag: None,
        })
    }

    fn update(&mut self, pos: Position, expanded: bool) -> Result<()> {
        if pos == self.pos && expanded == self.expanded {
            return Ok(());
        }
        let rel = |p: Position| (p.logo.0 - p.origin.0, p.logo.1 - p.origin.1);
        let repaint =
            pos.above != self.pos.above || rel(pos) != rel(self.pos) || expanded != self.expanded;
        if pos != self.pos {
            let c = &self.overlay.conn;
            c.configure_window(
                self.overlay.window,
                &ConfigureWindowAux::new().x(pos.origin.0).y(pos.origin.1),
            )?
            .check()?;
            c.configure_window(
                self.handle,
                &ConfigureWindowAux::new()
                    .x(pos.logo.0 - HANDLE / 2)
                    .y(pos.logo.1 - HANDLE / 2),
            )?
            .check()?;
        }
        if repaint {
            self.overlay
                .present(self.card.paint(pos, expanded)?.data_mut())?;
            self.overlay
                .conn
                .configure_window(
                    self.handle,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                )?
                .check()?;
        }
        self.pos = pos;
        self.expanded = expanded;
        Ok(())
    }
}

struct Caption {
    text: String,
    badge: Badge,
    pointer: (i32, i32),
    hide_at: Instant,
    folded: bool,
}

impl Caption {
    fn new(text: String, badge: Badge, pointer: (i32, i32)) -> Self {
        let mut caption = Self {
            text,
            badge,
            pointer,
            hide_at: Instant::now(),
            folded: false,
        };
        caption.reveal();
        caption
    }

    fn reveal(&mut self) {
        self.folded = false;
        self.hide_at = Instant::now()
            + Duration::from_secs((self.text.chars().count() as u64 / 12 + 4).clamp(8, 30));
    }

    fn expanded(&self, auto_hide: bool, interacting: bool) -> bool {
        !self.folded
            && (!auto_hide
                || self.badge == Badge::Checking
                || interacting
                || Instant::now() < self.hide_at)
    }
}

pub(crate) struct Replies {
    suspended: bool,
    settings: watch::Sender<Preferences>,
    prefs: Preferences,
    view: Option<View>,
    mic: bool,
    // A safety check temporarily takes precedence. Keep the reply's own
    // monitor, fold state and reading timer independent of the notice.
    reply: Option<Caption>,
    notice: Option<Caption>,
}

impl Replies {
    pub fn new(settings: watch::Sender<Preferences>, mic: bool) -> Self {
        let prefs = settings.borrow().clone();
        Self {
            settings,
            prefs,
            view: None,
            mic,
            suspended: false,
            reply: None,
            notice: None,
        }
    }

    pub fn set_visible(&mut self, visible: bool) {
        self.suspended = !visible;
        if !visible {
            self.view = None;
        }
    }

    pub fn clear(&mut self) {
        self.view = None;
        self.reply = None;
        self.notice = None;
    }

    pub fn active(&self) -> bool {
        self.reply.is_some() || self.notice.is_some()
    }

    pub fn show(
        &mut self,
        layout: &Layout,
        pointer: (i32, i32),
        text: &str,
        preview: bool,
    ) -> Result<()> {
        ensure!(
            !text.trim().is_empty() && text.len() <= 65536 && !text.contains('\0'),
            "Invalid reply text"
        );
        let badge = if preview {
            "Preview"
        } else if self.mic {
            "Listening"
        } else {
            "Skydive"
        };
        self.reply = Some(Caption::new(
            text.trim().to_owned(),
            Badge::Reply(badge),
            pointer,
        ));
        if self
            .notice
            .as_ref()
            .is_some_and(|n| n.badge == Badge::Checking)
        {
            return Ok(());
        }
        self.notice = None;
        self.view = None;
        self.tick(layout)
    }

    pub fn safety(
        &mut self,
        layout: &Layout,
        pointer: (i32, i32),
        kind: StatusKind,
        text: String,
    ) -> Result<()> {
        self.notice = match kind {
            StatusKind::SafetyCheck => Some(Caption::new(text, Badge::Checking, pointer)),
            StatusKind::SafetyBlocked => {
                // Keep the explanation on the same output as the check.
                let anchor = self.notice.as_ref().map_or(pointer, |n| n.pointer);
                Some(Caption::new(text, Badge::Blocked, anchor))
            }
            StatusKind::SafetyFinished if self.notice.is_some() => None,
            StatusKind::SafetyFinished | StatusKind::Message(_) => return Ok(()),
        };
        self.view = None;
        self.tick(layout)
    }

    fn place(prefs: &mut Preferences, layout: &Layout, point: (i32, i32)) {
        let Some(output) = layout.regions.iter().find(|o| o.rect.contains(point)) else {
            return;
        };
        let rect = output.rect;
        prefs.output = Some(output.name.clone());
        prefs.placement = Placement::Custom(
            ((point.0 - rect.x) * 1000 / rect.width as i32) as u16,
            ((point.1 - rect.y) * 1000 / rect.height as i32) as u16,
        );
    }

    pub fn tick(&mut self, layout: &Layout) -> Result<()> {
        let Some(caption) = self.notice.as_mut().or(self.reply.as_mut()) else {
            return Ok(());
        };
        let prefs = self.settings.borrow().clone();
        if self.view.as_ref().is_none_or(|v| v.drag.is_none()) && prefs != self.prefs {
            self.prefs = prefs;
            self.view = None;
            caption.reveal();
        }
        if self.suspended || !self.prefs.visible {
            return Ok(());
        }
        if self.view.is_none() {
            let rect = self.prefs.target(layout, caption.pointer).rect;
            let card = Card::new(&caption.text, caption.badge, self.prefs.size, rect)?;
            let pos = Position::new(rect, self.prefs.placement, card.size)?;
            let expanded = caption.expanded(self.prefs.auto_hide, false);
            self.view = Some(View::open(card, pos, expanded)?);
            return Ok(());
        }

        let v = self.view.as_mut().unwrap();
        let mut drag_to = None;
        let mut save = false;
        let mut reveal = false;
        while let Some(event) = v.overlay.conn.poll_for_event()? {
            match event {
                Event::EnterNotify(_) => {
                    v.hovered = true;
                    reveal = !v.expanded;
                }
                Event::LeaveNotify(_) => v.hovered = false,
                Event::ButtonPress(e) if e.detail == 1 => {
                    v.drag = Some(((e.root_x.into(), e.root_y.into()), v.pos.logo));
                }
                Event::MotionNotify(e) if v.drag.is_some() => {
                    let ((x, y), (cx, cy)) = v.drag.unwrap();
                    let (dx, dy) = (i32::from(e.root_x) - x, i32::from(e.root_y) - y);
                    if dx.abs().max(dy.abs()) >= 3 {
                        drag_to = Some((cx + dx, cy + dy));
                    }
                }
                Event::ButtonRelease(e) if e.detail == 1 => {
                    if let Some(((x, y), (cx, cy))) = v.drag.take() {
                        let (dx, dy) = (i32::from(e.root_x) - x, i32::from(e.root_y) - y);
                        if dx.abs().max(dy.abs()) >= 3 {
                            drag_to = Some((cx + dx, cy + dy));
                            save = true;
                        } else {
                            caption.folded = v.expanded;
                            reveal = !v.expanded;
                        }
                    }
                }
                _ => {}
            }
        }
        if reveal {
            caption.reveal();
        }
        if let Some(point) = drag_to {
            Self::place(&mut self.prefs, layout, point);
        }
        if save {
            self.settings.send_replace(self.prefs.clone());
            if let Err(err) = self.prefs.save() {
                eprintln!("[OVERLAY] Could not save reply position: {err:#}");
            }
        }
        let v = self.view.as_mut().unwrap();
        let rect = self.prefs.target(layout, caption.pointer).rect;
        let pos = Position::new(rect, self.prefs.placement, v.card.size)?;
        let expanded = caption.expanded(self.prefs.auto_hide, v.hovered || v.drag.is_some());
        v.update(pos, expanded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::Monitors;

    #[test]
    fn only_replies_interpret_math_in_the_caption_window() -> Result<()> {
        let rect = Rect {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        };
        let message = |badge| Card::new(r"Check \[x\] here", badge, 17, rect);
        assert_eq!(message(Badge::Reply("Listening"))?.message.line_count(), 3);
        for badge in [Badge::Checking, Badge::Blocked] {
            assert_eq!(message(badge)?.message.line_count(), 1);
        }
        Ok(())
    }

    #[test]
    fn wide_formulas_shrink_to_fit_the_reply_window() -> Result<()> {
        let width = WIDTH - 52;
        for text in [
            r"\[(a+b)^6=a^6+6a^5b+15a^4b^2+20a^3b^3+15a^2b^4+6ab^5+b^6\]",
            r"The expansion is \[(a+b)^6=a^6+6a^5b+15a^4b^2+20a^3b^3+15a^2b^4+6ab^5+b^6\]",
        ] {
            let block = fit(text, Badge::Reply("Listening"), 17, width, HEIGHT - 130)?;
            assert!(block.scale() < 1.0 && block.width <= width);
            // Every painted pixel is inside the text area.
            let margin = 60;
            let (w, h) = (block.width + 2 * margin, block.height + 2 * margin);
            let mut image = Pixmap::new(w as u32, h as u32).unwrap();
            block.draw(&mut image, margin, margin, Color(1., 1., 1., 1.));
            let painted = |x: i32, y: i32| image.pixel(x as u32, y as u32).unwrap().alpha() > 0;
            let outside = |x: i32, y: i32| {
                !(margin - 1..=margin + block.width).contains(&x)
                    || !(margin..margin + block.height).contains(&y)
            };
            let pixels = || (0..h).flat_map(|y| (0..w).map(move |x| (x, y)));
            assert!(pixels().any(|(x, y)| painted(x, y)));
            assert!(!pixels().any(|(x, y)| outside(x, y) && painted(x, y)));
        }
        // Balancing short lines must not shrink a formula that already fits.
        let text = r"Here is the short expansion of the square: $(a+b)^2=a^2+2ab+b^2$";
        assert_eq!(
            fit(text, Badge::Reply("Listening"), 17, width, HEIGHT - 130)?.scale(),
            1.0
        );
        Ok(())
    }

    #[test]
    fn safety_overlays_preserve_replies_and_respect_visibility() -> Result<()> {
        let layout = Layout::resolve(
            &[Output {
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
                name: "screen".into(),
                id: 1,
                primary: true,
                rotation: 1,
            }],
            &Monitors::All,
        )?;
        // Hidden captions exercise the lifecycle without opening a host display.
        let prefs = Preferences {
            visible: false,
            ..Default::default()
        };
        let mut bubbles = Replies::new(watch::channel(prefs).0, true);
        let anchor = (620, 240);
        bubbles.show(&layout, anchor, "Original reply", false)?;
        bubbles.reply.as_mut().unwrap().folded = true;
        bubbles.safety(
            &layout,
            (240, 90),
            StatusKind::SafetyCheck,
            "Safety check…".into(),
        )?;
        let notice = bubbles.notice.as_mut().unwrap();
        notice.hide_at = Instant::now();
        assert!(notice.expanded(true, false));
        bubbles.safety(&layout, (0, 0), StatusKind::SafetyFinished, String::new())?;
        let reply = bubbles.reply.as_ref().unwrap();
        assert!(reply.folded);
        assert_eq!(reply.pointer, anchor);
        assert_eq!(reply.text, "Original reply");
        assert!(bubbles.notice.is_none());
        bubbles.safety(
            &layout,
            anchor,
            StatusKind::SafetyCheck,
            "Safety check…".into(),
        )?;
        bubbles.show(&layout, (480, 125), "Newer reply", false)?;
        assert_eq!(bubbles.notice.as_ref().unwrap().badge, Badge::Checking);
        bubbles.safety(
            &layout,
            (0, 0),
            StatusKind::SafetyBlocked,
            "Blocked: sample".into(),
        )?;
        let notice = bubbles.notice.as_ref().unwrap();
        assert_eq!(notice.pointer, anchor);
        assert_eq!(notice.badge, Badge::Blocked);
        assert_eq!(bubbles.reply.as_ref().unwrap().text, "Newer reply");
        bubbles.show(&layout, anchor, "Next reply", false)?;
        assert!(bubbles.notice.is_none() && bubbles.view.is_none());
        bubbles.safety(
            &layout,
            anchor,
            StatusKind::SafetyCheck,
            "Safety check…".into(),
        )?;
        bubbles.clear();
        bubbles.safety(&layout, anchor, StatusKind::SafetyFinished, String::new())?;
        assert!(!bubbles.active());
        Ok(())
    }

    #[test]
    fn captions_follow_one_selected_output_and_fit_including_dragged_corners() -> Result<()> {
        let regions = [
            (1080, 207, 1920, 1080),
            (0, 0, 1080, 1920),
            (3000, 207, 1920, 1080),
            (1720, 1287, 640, 480),
        ];
        let outputs = regions
            .into_iter()
            .enumerate()
            .map(|(i, (x, y, width, height))| Output {
                rect: Rect {
                    x,
                    y,
                    width,
                    height,
                },
                name: format!("DP-{i}"),
                id: i as u32,
                primary: i == 0,
                rotation: 1,
            })
            .collect::<Vec<_>>();
        let layout = Layout::resolve(&outputs, &Monitors::All)?;
        let mut prefs = Preferences::default();
        assert_eq!(prefs.target(&layout, (4000, 1500)), &outputs[0]);
        assert_eq!(prefs.target(&layout, (3000, 500)), &outputs[2]);
        assert_eq!(prefs.target(&layout, (2000, 1500)), &outputs[3]);
        prefs.output = Some("DP-1".into());
        assert_eq!(prefs.target(&layout, (2000, 1500)), &outputs[1]);
        let single = Layout::resolve(&outputs, &Monitors::Select("DP-3".into()))?;
        assert_eq!(prefs.target(&single, (0, 0)), &outputs[3]);
        for o in &outputs {
            for text in ["Yes, I can hear you", &"Günaydın, 世界! ".repeat(180)] {
                let mut card = Card::new(text, Badge::Reply("Listening"), 23, o.rect)?;
                assert!(card.size.0 <= WIDTH && card.size.1 <= HEIGHT);
                for placement in [
                    Placement::Top,
                    Placement::Bottom,
                    Placement::Custom(0, 0),
                    Placement::Custom(1000, 1000),
                    Placement::Custom(500, 500),
                ] {
                    let pos = Position::new(o.rect, placement, card.size)?;
                    assert!(o.rect.contains(pos.origin) && o.rect.contains(pos.logo));
                    assert!(o.rect.contains((
                        pos.origin.0 + card.size.0 - 1,
                        pos.origin.1 + card.size.1 - 1
                    )));
                    let count = |p: Pixmap| p.pixels().iter().filter(|v| v.alpha() > 95).count();
                    let logo = count(card.paint(pos, false)?);
                    assert!(logo > 1000);
                    assert!(count(card.paint(pos, true)?) > logo + 2500);
                }
            }
        }
        let saved = serde_json::to_string(&prefs)?;
        assert_eq!(serde_json::from_str::<Preferences>(&saved)?, prefs);
        assert!(!saved.contains("Listening"));
        Ok(())
    }
}
