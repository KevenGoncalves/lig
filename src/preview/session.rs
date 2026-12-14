//! Adapter for Session's input, selection and VT screen ownership.
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use unicode_width::UnicodeWidthStr;

use super::{Event, Session, shifted};
use crate::engine::Suggestion;
use crate::keys::{Bindings, Key};
use crate::popup::{self, Rect};
use crate::preview::{
    self, Document, Request, Worker,
    config::ShowOn,
    layout::{self, Placement, Position},
    menu, mouse, render, target,
};

fn git_preview_mode(line: &str) -> Option<&'static str> {
    let parsed = crate::parser::parse(line);
    let [git, subcommand, args @ ..] = parsed.tokens.as_slice() else { return None };
    let git_command = matches!(git.value.as_str(), "git" | "git.exe")
        || cfg!(windows) && (git.value.eq_ignore_ascii_case("git") || git.value.eq_ignore_ascii_case("git.exe"));
    if !git_command
        || !line.trim_start().strip_prefix(&git.raw).is_some_and(|rest| rest.starts_with(char::is_whitespace))
        || parsed.current.redirect
        || args.iter().any(|token| token.redirect)
    {
        return None;
    }
    let mut args = args.iter().map(|token| token.value.as_str()).peekable();
    let mode = match (subcommand.value.as_str(), args.peek().copied()) {
        ("diff", Some("--cached" | "--staged")) | ("restore", Some("--staged" | "-S")) => {
            args.next();
            "staged"
        }
        ("diff" | "restore", _) => "worktree",
        ("add", _) => "add",
        _ => return None,
    };
    match args.next() {
        Some("--") => Some(mode),
        None if !parsed.current.value.starts_with('-') => Some(mode),
        _ => None,
    }
}

mod screen;

pub(super) use screen::ScreenTracking;

/// Bound the history used to account for full-screen scrolling after a prompt begins.
pub(super) const PROMPT_HISTORY: usize = 256;
const REFRESH: Duration = Duration::from_millis(500);

fn animation_frame_at(elapsed: Duration, duration_ms: u64) -> u8 {
    if duration_ms == 0 { 4 } else { (elapsed.as_millis() * 4 / u128::from(duration_ms)).min(4) as u8 }
}

#[cfg(unix)]
pub(super) fn watch_shutdown(sender: Sender<Event>) -> std::io::Result<()> {
    let mut signals = signal_hook::iterator::Signals::new([libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT])?;
    std::thread::Builder::new().name("lig-preview-signals".into()).spawn(move || {
        if let Some(signal) = signals.forever().next() {
            let _ = sender.send(Event::Shutdown(signal));
        }
    })?;
    Ok(())
}

#[cfg(unix)]
pub(super) fn terminate_shell(pid: Option<u32>) {
    if let Some(pid) = pid {
        // SAFETY: Lig owns the shell child in its private PTY; the child has not been reaped.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
            libc::kill(pid as i32, libc::SIGKILL);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Input {
    Toggle,
    Zoom,
    Open,
    Close,
    Up,
    Down,
    PageUp,
    PageDown,
}

enum PreviewLayout {
    Hidden,
    Scroll(u16),
    Vertical(popup::Layout),
    Horizontal(Rect),
}

pub(super) struct State {
    sender: Sender<Event>,
    pub(super) screen: ScreenTracking,
    worker: Option<Worker>,
    unavailable: bool,
    bindings: Vec<(Key, Input)>,
    pub(super) cwd: PathBuf,
    pub(super) input_tail: String,
    display: bool,
    wide_requested: bool,
    height_requested: bool,
    preferred_columns: u16,
    wide_order: Option<layout::WideOrder>,
    zoom_eligible: Option<bool>,
    selection: Option<usize>,
    hover_target: Option<(usize, PathBuf)>,
    hover_at: Option<Instant>,
    suppressed_selection: Option<(usize, PathBuf)>,
    request: Option<Request>,
    pending_id: u64,
    refresh_at: Option<Instant>,
    doc: Option<Arc<Document>>,
    title: String,
    title_icon: Option<(String, &'static str)>,
    loading_since: Option<Instant>,
    loading_frame: u8,
    animation_target: Option<(usize, PathBuf)>,
    animation_started: Option<Instant>,
    animation_frame: u8,
    scroll: usize,
    // Available areas for rendering. viewport() fits the frame for painting.
    placement: Option<Placement>,
    drawn: Option<Placement>,
    drawn_kitty_ids: Vec<u32>,
    paint: bool,
    colors: render::Colors,
    mouse: mouse::ModeGuard,
    framer: mouse::Framer,
    capture_until: Option<Instant>,
}

impl State {
    pub(super) fn new(config: &preview::Config, completion: &Bindings, sender: Sender<Event>) -> Self {
        let bindings = [
            (config.keys.toggle.as_str(), Input::Toggle),
            (config.keys.zoom.as_deref().unwrap_or_default(), Input::Zoom),
            (config.keys.open.as_str(), Input::Open),
            (config.keys.close.as_str(), Input::Close),
            (config.keys.up.as_str(), Input::Up),
            (config.keys.down.as_str(), Input::Down),
            (config.keys.page_up.as_str(), Input::PageUp),
            (config.keys.page_down.as_str(), Input::PageDown),
        ]
        .into_iter()
        .filter_map(|(key, action)| {
            let key = Key::parse_name(key)?;
            completion.action(&key).is_none().then_some((key, action))
        })
        .collect();
        Self {
            sender,
            screen: ScreenTracking::new(),
            worker: None,
            unavailable: false,
            bindings,
            cwd: PathBuf::new(),
            input_tail: String::new(),
            display: config.show_on == ShowOn::Always,
            wide_requested: false,
            height_requested: false,
            preferred_columns: 0,
            wide_order: None,
            zoom_eligible: None,
            selection: None,
            hover_target: None,
            hover_at: None,
            suppressed_selection: None,
            request: None,
            pending_id: 0,
            refresh_at: None,
            doc: None,
            title: String::new(),
            title_icon: None,
            loading_since: None,
            loading_frame: 0,
            animation_target: None,
            animation_started: None,
            animation_frame: 4,
            scroll: 0,
            placement: None,
            drawn: None,
            drawn_kitty_ids: Vec::new(),
            paint: false,
            colors: render::Colors::terminal(),
            mouse: mouse::ModeGuard::default(),
            framer: mouse::Framer::default(),
            capture_until: None,
        }
    }

    fn loading_wake(&self) -> Option<Instant> {
        let since = self.loading_since?;
        Some(since + Duration::from_millis(u64::from(self.loading_frame + 1) * 120))
    }

    fn animation_step(&self) -> u8 {
        self.animation_frame
    }

    fn animation_wake(&self, effect: preview::config::Animation, duration_ms: u64) -> Option<Instant> {
        if effect == preview::config::Animation::None || duration_ms == 0 {
            return None;
        }
        let start = self.animation_started?;
        let next = u64::from(self.animation_frame + 1);
        (self.animation_frame < 4).then_some(start + Duration::from_millis((next * duration_ms).div_ceil(4)))
    }

    fn reset_zoom(&mut self) {
        self.wide_requested = false;
        self.height_requested = false;
        self.wide_order = None;
    }

    fn cancel(&mut self) {
        if self.request.take().is_some()
            && let Some(worker) = &self.worker
        {
            self.pending_id = worker.cancel();
        }
        self.doc = None;
        self.zoom_eligible = None;
        self.height_requested = false;
        self.preferred_columns = 0;
        self.refresh_at = None;
        self.scroll = 0;
        self.placement = None;
        self.selection = None;
        self.loading_since = None;
        self.loading_frame = 0;
        self.animation_target = None;
        self.animation_started = None;
        self.animation_frame = 4;
    }

    fn request(&mut self, request: Request, config: &preview::Config) {
        if self.request.as_ref() == Some(&request) || self.unavailable {
            return;
        }
        if self.worker.is_none() {
            let sender = self.sender.clone();
            match Worker::start(config.clone(), move |id, result| {
                let _ = sender.send(Event::PreviewReady(id, result));
            }) {
                Ok(worker) => self.worker = Some(worker),
                Err(err) => {
                    crate::log(&format!("cannot start preview worker: {err}"));
                    self.unavailable = true;
                    return;
                }
            }
        }
        let same_file = self.request.as_ref().is_some_and(|old| old.path == request.path);
        let same_source = self.request.as_ref().is_some_and(|old| old.same_source(&request));
        let same_render =
            self.request.as_ref().is_some_and(|old| same_source && old.classify_only == request.classify_only);
        if !same_source {
            self.zoom_eligible = None;
            self.height_requested = false;
            self.preferred_columns = 0;
        }
        self.pending_id = self.worker.as_ref().unwrap().request(request.clone());
        self.title = render::title(&request.path);
        self.request = Some(request);
        if !same_file {
            self.scroll = 0;
        }
        if !same_render {
            self.doc = None;
            self.loading_since = Some(Instant::now());
            self.loading_frame = 0;
        }
        self.refresh_at = None;
        self.paint = true;
    }

    fn viewport(&self, config: &preview::Config, ui: &crate::config::Ui) -> Option<Placement> {
        let placement = self.placement?;
        self.request.as_ref()?;
        if !config.adaptive_size || placement.expanded() {
            return Some(placement);
        }
        let width = self.doc.as_ref().map_or(16, |doc| doc.width(ui));
        Some(placement.fit_width(width))
    }

    fn scroll(&mut self, down: bool, page: bool, config: &preview::Config, ui: &crate::config::Ui) -> bool {
        let Some(viewport) = self.viewport(config, ui).filter(|placement| self.drawn == Some(*placement)) else {
            return false;
        };
        let Some(doc) = self.doc.as_deref() else { return true };
        let height = usize::from(viewport.content().height);
        let step = if page { height.saturating_sub(1).max(1) } else { config.scroll_step };
        let scroll = if down {
            self.scroll.saturating_add(step).min(doc.content.lines().saturating_sub(height))
        } else {
            self.scroll.saturating_sub(step)
        };
        self.paint |= scroll != self.scroll;
        self.scroll = scroll;
        true
    }

    fn set_mouse(&mut self, enabled: bool, screen: &vt100::Screen, out: &mut Vec<u8>) {
        if !enabled && self.mouse.enabled() {
            self.capture_until = Some(Instant::now() + Duration::from_millis(100));
        }
        self.mouse.set(enabled, screen, out);
    }

    fn prompt(
        &self,
        screen: &vt100::Screen,
        prompt_top: Option<u16>,
        fallback_top: Option<u16>,
    ) -> std::ops::Range<u16> {
        let (rows, cols) = screen.size();
        let (cursor_row, cursor_col) = screen.cursor_position();
        let mut input_top = cursor_row;
        while input_top > 0 && screen.row_wrapped(input_top - 1) {
            input_top -= 1;
        }
        if let Some(top) = fallback_top {
            input_top = input_top.min(top);
        }
        // The end of the left buffer alone cannot protect a multi-row edit when the
        // cursor is moved up. Use the full buffer when reported, plus occupied screen rows.
        let mut final_row = cursor_row;
        let mut col = cursor_col;
        for c in self.input_tail.chars() {
            if c == '\n' {
                final_row = final_row.saturating_add(1);
                col = 0;
            } else {
                let width =
                    if c == '\t' { 8 - col % 8 } else { unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) as u16 };
                if col.saturating_add(width) > cols {
                    final_row = final_row.saturating_add(1);
                    col = 0;
                }
                col = col.saturating_add(width);
            }
        }
        let mut end = final_row.saturating_add(1).min(rows);
        while end < rows
            && (screen.row_wrapped(end - 1)
                || (0..cols).any(|col| screen.cell(end, col).is_some_and(|cell| cell.has_contents())))
        {
            end += 1;
        }

        let start = prompt_top.filter(|&start| start <= input_top);
        start.unwrap_or(0)..end
    }
}

fn side_menu(
    mut ui: crate::config::Ui,
    cols: u16,
    preferred: u16,
    layout_menu: impl Fn(&crate::config::Ui) -> Option<popup::Layout>,
) -> Option<(popup::Layout, Position, u16)> {
    if cols.saturating_sub(ui.min_width) < layout::MIN_SIDE_COLUMNS
        || ui.max_width.resolve(cols).is_some_and(|max| max < ui.min_width)
    {
        return None;
    }
    let natural = layout_menu(&ui)?;
    ui.width = crate::config::Size::Cells(ui.min_width);
    let narrow = layout_menu(&ui)?;
    let (_, room) = layout::side(narrow.rect, cols)?;
    let wanted = preferred.max(layout::MIN_SIDE_COLUMNS).min(room);
    // The popup stays anchored to the token until it hits the right edge.
    // These are the largest menu widths that leave the wanted room on each side.
    let anchor = narrow.rect.col;
    let left = if anchor >= wanted { cols - wanted } else { 0 };
    let right = cols.saturating_sub(anchor).saturating_sub(wanted);
    let width = natural.rect.width.max(narrow.rect.width).min(left.max(right));
    let menu = if width == natural.rect.width {
        natural
    } else {
        ui.width = crate::config::Size::Cells(width);
        layout_menu(&ui)?
    };
    let (side, width) = layout::side(menu.rect, cols)?;
    Some((menu, side, width))
}

impl Session {
    pub(super) fn mark_preview_prompt(&mut self) {
        let Some(preview) = &mut self.preview else { return };
        let screen = self.parser.screen();
        if !screen.alternate_screen() {
            preview.screen.prompt_top = Some(screen.cursor_position().0);
            if let Some(replay) = self.startup_cursor.as_mut().and_then(|probe| probe.replay.as_mut()) {
                replay.preview_prompt = Some(replay.bytes.len());
            }
        }
    }

    pub(super) fn reset_preview_prompt(&mut self) {
        let Some(preview) = &mut self.preview else { return };
        preview.screen.prompt_top = None;
        preview.input_tail.clear();
        if let Some(replay) = self.startup_cursor.as_mut().and_then(|probe| probe.replay.as_mut()) {
            replay.preview_prompt = None;
        }
    }

    pub(super) fn preview_selection_changed(&mut self) {
        if let Some(preview) = &mut self.preview {
            preview.selection = None;
            preview.height_requested = false;
        }
    }

    pub(super) fn reset_preview_zoom(&mut self) {
        if let Some(preview) = &mut self.preview {
            preview.reset_zoom();
        }
    }

    pub(super) fn preview_wake(&self) -> Option<Instant> {
        let preview = self.preview.as_ref()?;
        [
            preview.framer.wake(),
            preview.refresh_at,
            preview.hover_at,
            preview.loading_wake(),
            preview.animation_wake(self.cfg.preview.animation, self.cfg.preview.animation_duration_ms),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(super) fn preview_tick(&mut self) {
        let now = Instant::now();
        let auto_due = self.preview.as_ref().is_some_and(|p| p.hover_at.is_some_and(|at| at <= now));
        if auto_due {
            let target = self.preview.as_ref().and_then(|p| p.hover_target.as_ref());
            let still_selected = target.is_some_and(|(index, path)| {
                *index == self.selected
                    && self.items.get(*index).is_some_and(target::file_candidate)
                    && self
                        .items
                        .get(*index)
                        .and_then(|item| target::file_from_candidate(&self.line, item, &self.preview.as_ref()?.cwd))
                        == Some(path.clone())
            });
            if self.popup_open() && self.resync.is_none() && still_selected {
                if let Some(preview) = &mut self.preview {
                    preview.display = true;
                    preview.hover_at = None;
                    preview.paint = true;
                    preview.animation_started = Some(now);
                    preview.animation_frame = 0;
                    preview.animation_target = preview.hover_target.clone();
                    self.mark_dirty();
                }
            } else if let Some(preview) = &mut self.preview {
                preview.hover_at = None;
            }
        }
        let mut needs_redraw = false;
        if let Some(preview) = &mut self.preview {
            if let Some(since) = preview.loading_since {
                let frame = (since.elapsed().as_millis() / 120).min(u128::from(u8::MAX)) as u8;
                if frame > preview.loading_frame {
                    preview.loading_frame = frame;
                    needs_redraw = true;
                }
            }
            if self.cfg.preview.animation != preview::config::Animation::None
                && self.cfg.preview.animation_duration_ms > 0
                && let Some(started) = preview.animation_started
            {
                let frame = animation_frame_at(started.elapsed(), self.cfg.preview.animation_duration_ms);
                if frame > preview.animation_frame {
                    preview.animation_frame = frame;
                    needs_redraw = true;
                }
            }
            if needs_redraw {
                preview.paint = true;
            }
        }
        if needs_redraw {
            self.mark_dirty();
        }
        if let Some(bytes) = self.preview.as_mut().and_then(|p| p.framer.expired()) {
            self.on_input(&bytes);
        }
        let active = self.resync.is_none() && self.popup_open();
        if let Some(preview) = self.preview.as_mut().filter(|p| p.refresh_at.is_some_and(|at| at <= Instant::now())) {
            preview.refresh_at = None;
            if active && let (Some(worker), Some(request)) = (&preview.worker, &preview.request) {
                preview.pending_id = worker.request(request.clone());
            }
        }
    }

    pub(super) fn on_terminal_keys(&mut self, data: Vec<u8>) {
        self.on_preview_input(&data);
    }

    fn on_preview_input(&mut self, data: &[u8]) {
        let Some(preview) = self.preview.as_mut() else { return self.on_input(data) };
        let capture = preview.mouse.enabled()
            || (self.parser.screen().mouse_protocol_mode() == vt100::MouseProtocolMode::None
                && preview.capture_until.is_some_and(|deadline| deadline > Instant::now()));
        if !capture && !preview.framer.has_pending() {
            return self.on_input(data);
        }
        let mut keyboard = Vec::new();
        for input in preview.framer.feed(data, capture) {
            match input {
                mouse::Input::Bytes(bytes) => keyboard.extend(bytes),
                mouse::Input::Mouse(report) => {
                    if !keyboard.is_empty() {
                        self.on_input(&std::mem::take(&mut keyboard));
                    }
                    if self.popup_open()
                        && let Some(preview) = self.preview.as_mut().filter(|p| p.mouse.enabled())
                        && let Some(down) = preview.drawn.and_then(|place| report.scroll(place.content()))
                        && preview.scroll(down, false, &self.cfg.preview, &self.cfg.ui)
                    {
                        self.mark_dirty();
                    }
                }
            }
        }
        if !keyboard.is_empty() {
            self.on_input(&keyboard);
        }
    }

    pub(super) fn preview_key(&mut self, key: &Key) -> bool {
        if self.bindings.action(key).is_some() || self.remote.is_some() || self.history_mode || self.resync.is_some() {
            return false;
        }
        let Some(preview) = self.preview.as_mut() else { return false };
        let Some(action) = preview.bindings.iter().find_map(|(binding, action)| (binding == key).then_some(*action))
        else {
            return false;
        };
        match action {
            action @ (Input::Toggle | Input::Open | Input::Close) => {
                let Some(item) = self.items.get(self.selected).filter(|item| target::file_candidate(item)) else {
                    return false;
                };
                let current_key =
                    target::file_from_candidate(&self.line, item, &preview.cwd).map(|path| (self.selected, path));
                match action {
                    Input::Toggle => {
                        preview.display = !preview.display;
                        if preview.display {
                            preview.suppressed_selection = None;
                            preview.animation_target = current_key.clone();
                            preview.animation_started = Some(Instant::now());
                            preview.animation_frame = 0;
                        } else {
                            preview.suppressed_selection = current_key.clone();
                        }
                        preview.hover_at = None;
                    }
                    Input::Open => {
                        preview.display = true;
                        preview.suppressed_selection = None;
                        preview.hover_at = None;
                        preview.animation_target = current_key.clone();
                        preview.animation_started = Some(Instant::now());
                        preview.animation_frame = 0;
                    }
                    Input::Close if preview.display => {
                        preview.display = false;
                        preview.suppressed_selection = current_key.clone();
                        preview.hover_at = None;
                    }
                    Input::Close => return false,
                    _ => unreachable!(),
                }
                true
            }
            Input::Zoom => {
                let Some(drawn) = preview.drawn else { return false };
                if !preview.display || preview.selection != Some(self.selected) {
                    return false;
                }
                if preview.zoom_eligible == Some(true) {
                    if preview.wide_requested {
                        preview.reset_zoom();
                    } else {
                        preview.wide_requested = true;
                    }
                } else if preview.doc.as_ref().is_some_and(|doc| doc.height_zoom) {
                    preview.height_requested =
                        !preview.height_requested && drawn.frame.height < self.cfg.preview.max_height;
                }
                true
            }
            _ if preview.selection != Some(self.selected) => false,
            _ => preview.scroll(
                matches!(action, Input::Down | Input::PageDown),
                matches!(action, Input::PageUp | Input::PageDown),
                &self.cfg.preview,
                &self.cfg.ui,
            ),
        }
    }

    pub(super) fn on_preview_ready(&mut self, id: u64, result: Arc<Document>) {
        if let Some(preview) = self.preview.as_mut().filter(|p| p.pending_id == id)
            && let Some(request) = &preview.request
        {
            preview.zoom_eligible = Some(result.supports_zoom());
            if request.classify_only {
                preview.loading_since = None;
                self.mark_dirty();
                return;
            }
            if !result.height_zoom {
                preview.height_requested = false;
            }
            if preview.placement.is_some_and(|pane| !pane.expanded()) {
                // A width-sensitive backend may return shorter lines on a narrower viewport.
                preview.preferred_columns = preview.preferred_columns.max(result.width(&self.cfg.ui).saturating_add(2));
            }
            preview.refresh_at = request.git_mode.is_none().then(|| Instant::now() + REFRESH);
            if preview.doc.as_ref().is_none_or(|old| !Arc::ptr_eq(old, &result)) {
                preview.doc = Some(result);
                preview.loading_since = None;
                preview.paint = true;
                self.mark_dirty();
            }
        }
    }

    pub(super) fn layout_preview(
        &mut self,
        out: &mut Vec<u8>,
        list: &mut Option<popup::Layout>,
        items: &[Suggestion],
        fresh: bool,
    ) -> Option<Rect> {
        self.preview.as_ref()?;
        let known_from = self.known_from();
        let mut layout = self.sync_preview(list.as_ref(), items, fresh, known_from, true);
        if let PreviewLayout::Scroll(rows) = layout {
            let prompt = self.preview.as_ref().and_then(|preview| preview.screen.prompt_top);
            self.scroll_popup(out, rows);
            if let Some(preview) = &mut self.preview {
                preview.screen.prompt_top = prompt.map(|row| row.saturating_sub(rows));
            }
            *list = self.popup_layout(items);
            let known_from = self.known_from();
            layout = self.sync_preview(list.as_ref(), items, fresh, known_from, false);
        }
        match layout {
            PreviewLayout::Vertical(menu) => *list = Some(menu),
            PreviewLayout::Horizontal(rect) => return Some(rect),
            PreviewLayout::Hidden | PreviewLayout::Scroll(_) => {}
        }
        None
    }

    pub(super) fn has_preview_layout(&self) -> bool {
        self.preview.as_ref().is_some_and(|preview| preview.placement.is_some())
    }

    fn sync_preview(
        &mut self,
        list: Option<&popup::Layout>,
        items: &[Suggestion],
        fresh: bool,
        known_from: u16,
        may_scroll: bool,
    ) -> PreviewLayout {
        let menu_closed = !self.can_show()
            || !self.completion_requested()
            || self.remote.is_some()
            || self.history_mode
            || self.dismissed.as_deref() == Some(self.line.as_str())
            || (self.items_line == self.line && self.items.is_empty() && self.loading.is_none());
        let Some(preview) = self.preview.as_mut() else { return PreviewLayout::Hidden };
        if menu_closed {
            preview.cancel();
            preview.hover_target = None;
            preview.hover_at = None;
            preview.reset_zoom();
            preview.suppressed_selection = None;
            preview.display = self.cfg.preview.show_on == ShowOn::Always;
            return PreviewLayout::Hidden;
        }
        if !fresh || preview.unavailable {
            preview.cancel();
            preview.hover_target = None;
            preview.hover_at = None;
            return PreviewLayout::Hidden;
        }
        let candidate = items
            .get(self.selected)
            .filter(|item| target::file_candidate(item))
            .and_then(|item| target::file_from_candidate(&self.line, item, &preview.cwd).map(|path| (item, path)));
        let Some((item, path)) = candidate else {
            preview.cancel();
            preview.hover_target = None;
            preview.hover_at = None;
            preview.suppressed_selection = None;
            preview.display = self.cfg.preview.show_on == ShowOn::Always;
            return PreviewLayout::Hidden;
        };
        let key = (self.selected, path.clone());
        let config = &self.cfg.preview;
        let mut request = Request {
            path,
            cwd: preview.cwd.clone(),
            search_path: self.env.path.clone(),
            viewport: (0, 0),
            classify_only: false,
            git_mode: (config.git.backend != preview::config::Backend::Native && preview.input_tail.is_empty())
                .then(|| git_preview_mode(&self.line))
                .flatten()
                .filter(|mode| *mode != "add" || item.kind != crate::engine::Kind::Folder),
        };
        let same_source = preview.request.as_ref().is_some_and(|old| old.same_source(&request));
        let eligible = if same_source { preview.zoom_eligible } else { None };
        let wide = preview.wide_requested && eligible == Some(true);
        let tall = same_source && preview.height_requested;
        let (glyph, color) =
            crate::icons::glyph(item.kind, item.icon, &item.label, crate::icons::use_nerd(&self.cfg.ui.icons));
        preview.title_icon = (self.cfg.ui.icons != "none").then(|| (glyph.to_owned(), color));
        let changed = preview.animation_target.as_ref().is_some_and(|current| current != &key);
        if changed {
            preview.animation_target = None;
            preview.hover_at = None;
            preview.hover_target = None;
            match self.cfg.preview.show_on {
                ShowOn::Always => {
                    preview.display = true;
                    preview.suppressed_selection = None;
                }
                ShowOn::KeyToggle | ShowOn::OnHover => preview.display = false,
            }
        }
        if preview.suppressed_selection.as_ref() != Some(&key) {
            preview.suppressed_selection = None;
        }
        if (wide || config.show_on == ShowOn::Always) && preview.suppressed_selection.is_none() {
            preview.display = true;
        }
        if !preview.display {
            if self.cfg.preview.show_on == ShowOn::OnHover && preview.suppressed_selection.is_none() {
                if preview.hover_target.as_ref() != Some(&key) {
                    preview.hover_target = Some(key.clone());
                    preview.hover_at =
                        Some(Instant::now() + Duration::from_millis(self.cfg.preview.on_hover_open_delay));
                }
            } else {
                preview.hover_target = None;
                preview.hover_at = None;
            }
            if preview.wide_requested && preview.suppressed_selection.is_none() {
                preview.placement = None;
                preview.selection = None;
                if eligible.is_none() {
                    request.classify_only = true;
                    preview.request(request, config);
                }
            } else {
                preview.cancel();
            }
            return PreviewLayout::Hidden;
        }
        preview.hover_target = None;
        preview.hover_at = None;
        if preview.animation_target.as_ref() != Some(&key) {
            preview.animation_target = Some(key.clone());
            preview.animation_started = Some(Instant::now());
            preview.animation_frame = 0;
        }
        let screen = self.parser.screen();
        let size = screen.size();
        let cursor = screen.cursor_position();
        let prompt = preview.prompt(screen, preview.screen.prompt_top, self.prompt_end.as_ref().map(|p| p.row));
        let may_scroll = may_scroll && !screen.alternate_screen();
        let minimum = config.min_height;

        let (layout, placement, request_height) = if wide {
            let height = menu::height(&self.cfg.ui, size.1);
            match layout::expanded(size, known_from, prompt, minimum, height, preview.wide_order, may_scroll) {
                layout::Wide::Fit { menu: row, preview: placement, order } => {
                    preview.wide_order = Some(order);
                    let menu = Rect { row, col: 0, height, width: size.1 };
                    (PreviewLayout::Horizontal(menu), placement, placement.frame.height)
                }
                layout::Wide::Scroll { rows, order } => {
                    preview.wide_order = Some(order);
                    return PreviewLayout::Scroll(rows);
                }
                layout::Wide::Hidden => {
                    preview.placement = None;
                    return PreviewLayout::Hidden;
                }
            }
        } else {
            let token: String = self.line.chars().rev().take(item.delete).collect();
            let token_width = token.width().min(usize::from(u16::MAX)) as u16;
            // Measure the menu in an unobstructed band before placing it next to the real prompt.
            let layout_menu = |ui: &crate::config::Ui| popup::layout(ui, items, size, (0, cursor.1), token_width);
            let mut ui = self.cfg.ui.clone();
            ui.descriptions = false;
            let preferred = if same_source { preview.preferred_columns } else { 0 };
            let Some((mut menu, position, width)) = side_menu(ui, size.1, preferred, layout_menu) else {
                preview.placement = None;
                if preview.wide_requested && eligible.is_none() {
                    request.classify_only = true;
                    preview.request(request, config);
                }
                return PreviewLayout::Hidden;
            };
            let above = prompt.start.saturating_sub(known_from);
            let below = size.0.saturating_sub(prompt.end.max(known_from));
            let available = above.max(below);
            let menu_height =
                if available >= menu.minimum_height() { menu.rect.height.min(available) } else { menu.rect.height };
            let doc = preview.request.as_ref().filter(|old| old.same_source(&request)).and(preview.doc.as_deref());
            // Until the content arrives, fit alongside the menu without scrolling for the preview minimum.
            let short = doc.is_none_or(|doc| doc.content.lines() + 2 <= usize::from(menu.rect.height));
            let floor = if short { 0 } else { minimum };
            let preview_height = if tall { config.max_height } else { menu_height.max(floor) };
            // Keep the worker's viewport independent of content fitting, so output cannot resize its own request.
            let reachable = if screen.alternate_screen() { available } else { above.max(below + prompt.start) };
            let request_height = menu_height.max(minimum).min(reachable);
            let prefer_above = list.is_some_and(|menu| menu.rect.row < prompt.start);
            let band = match layout::rows(
                size.0,
                known_from,
                prompt,
                menu.minimum_height(),
                preview_height,
                prefer_above,
                may_scroll && !tall,
            ) {
                layout::Rows::Fit(band) => band,
                layout::Rows::Scroll(rows) => return PreviewLayout::Scroll(rows),
                layout::Rows::Hidden => {
                    preview.cancel();
                    return PreviewLayout::Hidden;
                }
            };
            menu.rect.height = menu.rect.height.min(band.height());
            menu.rect.row = band.next_to_prompt(menu.rect.height);
            let height = if tall { config.max_height } else { menu.rect.height.max(floor) }.min(band.height());
            let request_height =
                if tall || doc.is_some_and(|doc| matches!(doc.content, crate::preview::Content::Graphics(_))) {
                    height
                } else {
                    request_height
                };
            let col = if position == Position::Right { menu.rect.col + menu.rect.width } else { menu.rect.col - width };
            let placement =
                Placement { frame: Rect { row: band.next_to_prompt(height), col, height, width }, position };
            (PreviewLayout::Vertical(menu), placement, request_height)
        };
        let r = Placement { frame: Rect { height: request_height, ..placement.frame }, ..placement }.content();
        request.viewport = (r.width, r.height);
        preview.request(request, config);
        preview.selection = Some(self.selected);
        preview.placement = Some(placement);
        layout
    }

    pub(super) fn erase_preview(&mut self, out: &mut Vec<u8>) {
        let Some(preview) = self.preview.as_mut() else { return };
        preview.set_mouse(false, self.parser.screen(), out);
        let placement = preview.drawn.take();
        let image_ids = std::mem::take(&mut preview.drawn_kitty_ids);
        if let Some(placement) = placement {
            self.begin_sync(out);
            render::clear_graphics(&image_ids, out);
            popup::erase(out, self.parser.screen(), placement.frame);
            popup::restore_cursor(out, self.parser.screen());
        }
    }

    pub(super) fn reconcile_preview(&mut self, out: &mut Vec<u8>) {
        if let Some(state) = &self.preview
            && state.drawn.is_some()
            && state.drawn != state.viewport(&self.cfg.preview, &self.cfg.ui)
        {
            self.erase_preview(out);
        }
    }

    pub(super) fn draw_preview(&mut self, out: &mut Vec<u8>) {
        let Some(preview) = self.preview.as_mut() else { return };
        let Some(placement) = preview.viewport(&self.cfg.preview, &self.cfg.ui) else {
            self.erase_preview(out);
            return;
        };
        if preview.paint || preview.drawn != Some(placement) {
            render::clear_graphics(&preview.drawn_kitty_ids, out);
            preview.drawn_kitty_ids.clear();
            let height = usize::from(placement.content().height);
            if let Some(doc) = preview.doc.as_deref() {
                preview.scroll = preview.scroll.min(doc.content.lines().saturating_sub(height));
            }
            render::draw(
                out,
                &self.cfg.ui,
                placement,
                preview.doc.as_deref().map(|doc| &doc.content),
                if self.cfg.preview.show_title { &preview.title } else { "" },
                preview.scroll,
                render::Options {
                    colors: preview.colors,
                    title_icon: self.cfg.preview.show_title.then(|| preview.title_icon.clone()).flatten(),
                    loading_frame: preview.loading_frame,
                    animation: (self.cfg.preview.animation != preview::config::Animation::None
                        && self.cfg.preview.animation_duration_ms > 0
                        && preview.animation_step() < 4)
                        .then_some((self.cfg.preview.animation, preview.animation_step())),
                },
            );
            if let Some(crate::preview::Content::Graphics(image)) = preview.doc.as_deref().map(|doc| &doc.content) {
                preview.drawn_kitty_ids.clone_from(&image.kitty_ids);
            }
            preview.drawn = Some(placement);
            preview.paint = false;
        }
        let mouse =
            self.cfg.preview.mouse && self.parser.screen().mouse_protocol_mode() == vt100::MouseProtocolMode::None;
        preview.set_mouse(mouse, self.parser.screen(), out);
    }

    pub(super) fn preview_prompt_on_resize(&self, cols: u16, report: Option<(u16, u16)>) -> Option<u16> {
        let preview = self.preview.as_ref()?;
        let top = preview.screen.prompt_top?;
        let screen = self.parser.screen();
        let (_, old_cols) = screen.size();
        if cols == old_cols {
            return Some(top);
        }
        if !preview.wide_requested {
            return None;
        }
        let (row, col) = screen.cursor_position();
        if screen.alternate_screen()
            || top > row
            || report?.1 != col + 1
            || col + 1 >= cols.min(old_cols)
            || (top > 0 && screen.row_wrapped(top - 1))
        {
            return None;
        }
        // Unwrapped prompt rows that still fit at the new width move with the reported cursor.
        let clipped = |row| {
            (cols.saturating_sub(1)..old_cols)
                .any(|col| screen.cell(row, col).is_some_and(|cell| cell.has_contents() || cell.is_wide_continuation()))
        };
        (top..=row).all(|row| !screen.row_wrapped(row) && (cols >= old_cols || !clipped(row))).then_some(top)
    }

    pub(super) fn preview_resizing(&mut self, _size: (u16, u16)) {
        let Some(preview) = self.preview.as_mut() else { return };
        let mut bytes = vec![];
        preview.set_mouse(false, self.parser.screen(), &mut bytes);
        if let (Some(worker), Some(request)) = (&preview.worker, &mut preview.request) {
            preview.pending_id = worker.cancel();
            request.viewport = (0, 0);
            preview.refresh_at = None;
        }
        self.write_out(&bytes);
    }

    pub(super) fn preview_resynced(&mut self, prompt: Option<u16>, shift: i32, rows: u16, rewrapped: bool) {
        if let Some(preview) = &mut self.preview {
            preview.screen.prompt_top = prompt.map(|row| (i32::from(row) - shift).clamp(0, i32::from(rows) - 1) as u16);
            if rewrapped {
                preview.screen.resized(self.parser.screen().alternate_screen());
            }
            preview.drawn =
                preview.drawn.and_then(|p| shifted(p.frame, shift, rows).map(|frame| Placement { frame, ..p }));
            preview.paint = true;
        }
    }

    pub(super) fn preview_theme_changed(&mut self) {
        if let Some(preview) = &mut self.preview {
            preview.paint = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{animation_frame_at, git_preview_mode};
    use std::time::Duration;

    #[test]
    fn animation_duration_controls_the_four_transition_frames() {
        assert_eq!(animation_frame_at(Duration::ZERO, 300), 0);
        assert_eq!(animation_frame_at(Duration::from_millis(75), 300), 1);
        assert_eq!(animation_frame_at(Duration::from_millis(300), 300), 4);
        assert_eq!(animation_frame_at(Duration::ZERO, 0), 4);
    }

    #[test]
    fn git_preview_only_handles_known_comparisons() {
        assert_eq!(git_preview_mode("git restore -S file.txt"), Some("staged"));
        assert_eq!(git_preview_mode("git diff --cached file.txt"), Some("staged"));
        assert_eq!(git_preview_mode("git diff -- file --staged"), Some("worktree"));
        assert_eq!(git_preview_mode("git diff HEAD -- file.txt"), None);
        assert_eq!(git_preview_mode("git diff --stat -- file.txt"), None);
        assert_eq!(git_preview_mode("GIT_INDEX_FILE=other git diff file.txt"), None);
    }
}
