//! Folder list overlay (key `F`): pick one of the image folders found under the opened root.
//! A dimmed backdrop and a centred, row-virtualised panel. The overlay owns the keyboard and the pointer
//! while open: every key, text and wheel event is removed from the frame's input, and a full-window
//! backdrop widget sits above the viewer so pointer interaction cannot reach it.

use eframe::egui::{
    self, Align2, Color32, Event, FontId, Key, Order, Pos2, Rect, Sense, Stroke, StrokeKind, UiBuilder, Vec2,
};

/// One line of the list, built by the viewer each frame the overlay is open.
pub struct Row<'a> {
    /// Folder path relative to the opened root (empty string for the root itself).
    pub rel_path: &'a str,
    pub frames: usize,
    pub rejected: usize,
    /// Opened earlier in this session.
    pub visited: bool,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    /// Open the folder at this row index.
    Open(usize),
    Close,
}

const ROW_H: f32 = 22.0;
const HEADER_H: f32 = 34.0;
const PAD: f32 = 10.0;
const FONT_SIZE: f32 = 13.0;
const TEXT: Color32 = Color32::from_gray(190);
const DIM: Color32 = Color32::from_gray(120);
const BRIGHT: Color32 = Color32::from_gray(240);
const ACCENT: Color32 = Color32::from_rgb(90, 160, 230);
const FRAME_CHARS: usize = 6;
const REJECTED_CHARS: usize = 14;
const ELLIPSIS: &str = "...";

/// Selection movement requested by a key.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Nav {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

/// How the next frame must position the scroll area.
#[derive(Clone, Copy, PartialEq, Default)]
enum Reveal {
    #[default]
    Keep,
    /// Selection moved: scroll just enough to show it.
    Minimal,
    /// List just opened: centre the selection.
    Centre,
}

#[derive(Default)]
pub struct FolderList {
    open: bool,
    selected: usize,
    reveal: Reveal,
    /// Scroll offset reported by the scroll area on the previous frame.
    offset: f32,
}

impl FolderList {
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Opens the list with row `current` selected and scrolled into view.
    pub fn open_at(&mut self, current: usize) {
        self.open = true;
        self.selected = current;
        self.reveal = Reveal::Centre;
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    /// Draws the overlay and handles its own keyboard and mouse input. Call only while open.
    /// `current` is the row of the folder being viewed. Returns what the user chose, if anything.
    pub fn show(&mut self, ctx: &egui::Context, rows: &[Row], current: usize) -> Option<Action> {
        let screen = ctx.content_rect();
        let panel = panel_rect(screen, rows.len());
        let list = list_rect(panel);
        self.selected = clamp_selected(self.selected, rows.len());
        let mut action = self.take_keys(ctx, rows.len(), page_size(list.height()));
        self.apply_reveal(list.height());
        if let Some(a) = self.draw(ctx, screen, panel, list, rows, current) {
            action = action.or(Some(a));
        }
        // Whatever the scroll area left over (wheel, pinch) must not reach the viewer either.
        ctx.input_mut(|i| {
            i.smooth_scroll_delta = Vec2::ZERO;
        });
        action
    }

    /// Consumes every key-related event; applies movement and returns Enter/F/Esc results.
    fn take_keys(&mut self, ctx: &egui::Context, len: usize, page: usize) -> Option<Action> {
        let mut action = None;
        let mut moved = false;
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                match e {
                    Event::Key { key, pressed: true, repeat, modifiers, .. } => {
                        if let Some(nav) = nav_key(*key) {
                            self.selected = move_selection(self.selected, len, nav, page);
                            moved = true;
                        } else if !*repeat && action.is_none() && !modifiers.command {
                            action = match key {
                                Key::Enter if len > 0 => Some(Action::Open(self.selected)),
                                Key::F | Key::Escape => Some(Action::Close),
                                _ => None,
                            };
                        }
                    }
                    Event::Key { .. } | Event::Text(_) | Event::Copy | Event::Cut | Event::Paste(_) => {}
                    Event::MouseWheel { .. } | Event::Zoom(_) => {}
                    _ => return true,
                }
                false
            });
        });
        if moved {
            self.reveal = Reveal::Minimal;
        }
        action
    }

    /// Resolves the pending reveal into a scroll offset stored for the draw step.
    fn apply_reveal(&mut self, view_h: f32) {
        let centre = self.reveal == Reveal::Centre;
        if self.reveal != Reveal::Keep {
            if let Some(o) = scroll_target(self.offset, view_h, ROW_H, self.selected, centre) {
                self.offset = o;
            } else {
                self.reveal = Reveal::Keep;
            }
        }
    }

    fn draw(
        &mut self,
        ctx: &egui::Context,
        screen: Rect,
        panel: Rect,
        list: Rect,
        rows: &[Row],
        current: usize,
    ) -> Option<Action> {
        let mut action = None;
        egui::Area::new(egui::Id::unique("folder_list_overlay"))
            .order(Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let backdrop = ui.interact(screen, egui::Id::unique("folder_list_backdrop"), Sense::click_and_drag());
                let painter = ui.painter().clone();
                painter.rect_filled(screen, 0.0, Color32::from_black_alpha(170));
                painter.rect_filled(panel, 6.0, Color32::from_gray(22));
                painter.rect_stroke(panel, 6.0, Stroke::new(1.0, Color32::from_gray(60)), StrokeKind::Inside);
                draw_header(&painter, panel, rows.len());
                if rows.is_empty() {
                    let font = FontId::monospace(FONT_SIZE);
                    painter.text(list.center(), Align2::CENTER_CENTER, "no image folders found", font, DIM);
                } else {
                    action = self.draw_rows(ui, list, rows, current);
                }
                let outside = backdrop.hover_pos().is_none_or(|p| !panel.contains(p));
                if action.is_none() && backdrop.clicked() && outside {
                    action = Some(Action::Close);
                }
            });
        action
    }

    fn draw_rows(&mut self, ui: &mut egui::Ui, list: Rect, rows: &[Row], current: usize) -> Option<Action> {
        let font = FontId::monospace(FONT_SIZE);
        let cw = ui.painter().layout_no_wrap("0".into(), font.clone(), TEXT).size().x;
        let mut child = ui.new_child(UiBuilder::new().max_rect(list));
        child.spacing_mut().item_spacing.y = 0.0;
        let mut area = egui::ScrollArea::vertical().auto_shrink(false).id_salt("folder_list_rows");
        if self.reveal != Reveal::Keep {
            area = area.vertical_scroll_offset(self.offset);
            self.reveal = Reveal::Keep;
        }
        let mut clicked = None;
        let selected = self.selected;
        let out = area.show_rows(&mut child, ROW_H, rows.len(), |ui, range| {
            let width = ui.available_width();
            for idx in range {
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
                let flags = RowFlags { current: idx == current, selected: idx == selected, hovered: resp.hovered() };
                draw_row(ui, rect, &rows[idx], flags, &font, cw);
                if resp.clicked() {
                    clicked = Some(idx);
                }
            }
        });
        self.offset = out.state.clamped_offset().y;
        clicked.map(|idx| {
            self.selected = idx;
            Action::Open(idx)
        })
    }
}

struct RowFlags {
    current: bool,
    selected: bool,
    hovered: bool,
}

fn draw_header(painter: &egui::Painter, panel: Rect, count: usize) {
    let font = FontId::monospace(FONT_SIZE);
    let y = panel.top() + HEADER_H / 2.0 + 2.0;
    let title = if count == 1 { "1 folder".to_string() } else { format!("{count} folders") };
    painter.text(Pos2::new(panel.left() + PAD + 2.0, y), Align2::LEFT_CENTER, title, font.clone(), BRIGHT);
    let hint = "Up/Down PgUp/PgDn Home/End   Enter open   F/Esc close";
    painter.text(Pos2::new(panel.right() - PAD - 2.0, y), Align2::RIGHT_CENTER, hint, font, DIM);
}

/// Paints one row: state background, visited dot, shortened path, frame count, rejected count.
fn draw_row(ui: &egui::Ui, rect: Rect, row: &Row, flags: RowFlags, font: &FontId, cw: f32) {
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    if flags.selected {
        painter.rect_filled(rect, 3.0, Color32::from_rgb(40, 66, 96));
    } else if flags.hovered {
        painter.rect_filled(rect, 3.0, Color32::from_gray(40));
    }
    if flags.current {
        let bar = Rect::from_min_size(rect.min + Vec2::new(0.0, 2.0), Vec2::new(3.0, ROW_H - 4.0));
        painter.rect_filled(bar, 1.0, ACCENT);
    }
    let cy = rect.center().y;
    if row.visited {
        painter.circle_filled(Pos2::new(rect.left() + 14.0, cy), 3.0, if flags.current { ACCENT } else { DIM });
    }
    let right = rect.right() - 12.0;
    let rej_left = right - cw * REJECTED_CHARS as f32;
    let frames_right = rej_left - cw * 2.0;
    let path_left = rect.left() + 28.0;
    let path_right = frames_right - cw * FRAME_CHARS as f32 - cw * 2.0;
    let budget = ((path_right - path_left) / cw).floor().max(0.0) as usize;
    let color = if flags.current || flags.selected { BRIGHT } else { TEXT };
    let path = shorten_left(display_path(row.rel_path), budget);
    painter.text(Pos2::new(path_left, cy), Align2::LEFT_CENTER, path, font.clone(), color);
    painter.text(Pos2::new(frames_right, cy), Align2::RIGHT_CENTER, row.frames, font.clone(), color);
    if row.rejected > 0 {
        let text = format!("{} rejected", row.rejected);
        painter.text(Pos2::new(right, cy), Align2::RIGHT_CENTER, text, font.clone(), Color32::from_rgb(220, 120, 110));
    }
}

fn display_path(rel: &str) -> &str {
    if rel.is_empty() { "." } else { rel }
}

fn nav_key(key: Key) -> Option<Nav> {
    match key {
        Key::ArrowUp => Some(Nav::Up),
        Key::ArrowDown => Some(Nav::Down),
        Key::PageUp => Some(Nav::PageUp),
        Key::PageDown => Some(Nav::PageDown),
        Key::Home => Some(Nav::Home),
        Key::End => Some(Nav::End),
        _ => None,
    }
}

/// Panel rectangle: about 70% of the window width, up to 80% of its height, centred.
fn panel_rect(screen: Rect, rows: usize) -> Rect {
    let width = (screen.width() * 0.7).clamp(480.0, 1200.0).min((screen.width() - 16.0).max(0.0));
    let wanted = HEADER_H + PAD + rows.max(1) as f32 * ROW_H + PAD;
    let height = wanted.min(screen.height() * 0.8).max(HEADER_H + PAD * 2.0 + ROW_H).min(screen.height());
    Rect::from_center_size(screen.center(), Vec2::new(width, height))
}

/// The scrollable part of the panel.
fn list_rect(panel: Rect) -> Rect {
    Rect::from_min_max(panel.min + Vec2::new(PAD, HEADER_H), panel.max - Vec2::splat(PAD))
}

/// Rows moved by PageUp/PageDown: one less than fits, at least one.
fn page_size(view_h: f32) -> usize {
    ((view_h / ROW_H).floor() as usize).saturating_sub(1).max(1)
}

fn clamp_selected(selected: usize, len: usize) -> usize {
    selected.min(len.saturating_sub(1))
}

fn move_selection(selected: usize, len: usize, nav: Nav, page: usize) -> usize {
    let last = len.saturating_sub(1);
    let sel = selected.min(last);
    match nav {
        Nav::Up => sel.saturating_sub(1),
        Nav::Down => (sel + 1).min(last),
        Nav::PageUp => sel.saturating_sub(page),
        Nav::PageDown => (sel + page).min(last),
        Nav::Home => 0,
        Nav::End => last,
    }
}

/// New scroll offset that shows row `sel` (centred if `centre`), or `None` if it is already fully visible.
fn scroll_target(offset: f32, view_h: f32, stride: f32, sel: usize, centre: bool) -> Option<f32> {
    let top = sel as f32 * stride;
    if centre {
        return Some((top - (view_h - stride) / 2.0).max(0.0));
    }
    if top < offset {
        Some(top)
    } else if top + stride > offset + view_h {
        Some(top + stride - view_h)
    } else {
        None
    }
}

/// Keeps the last `budget` characters, replacing the cut part with a leading ellipsis.
/// Limitation: counts chars, not display width; wide (CJK) glyphs may overrun the budget slightly.
fn shorten_left(path: &str, budget: usize) -> String {
    let count = path.chars().count();
    if count <= budget {
        return path.to_string();
    }
    let prefix = if budget < ELLIPSIS.len() { "" } else { ELLIPSIS };
    let keep = budget - prefix.len();
    let start = path.char_indices().nth(count - keep).map_or(path.len(), |(i, _)| i);
    let tail = &path[start..];
    format!("{prefix}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movement_clamps_at_both_ends() {
        assert_eq!(move_selection(0, 10, Nav::Up, 5), 0);
        assert_eq!(move_selection(9, 10, Nav::Down, 5), 9);
        assert_eq!(move_selection(3, 10, Nav::Down, 5), 4);
        assert_eq!(move_selection(3, 10, Nav::Up, 5), 2);
        assert_eq!(move_selection(3, 10, Nav::PageUp, 5), 0);
        assert_eq!(move_selection(3, 10, Nav::PageDown, 5), 8);
        assert_eq!(move_selection(8, 10, Nav::PageDown, 5), 9);
        assert_eq!(move_selection(5, 10, Nav::Home, 5), 0);
        assert_eq!(move_selection(5, 10, Nav::End, 5), 9);
    }

    #[test]
    fn empty_list_stays_at_zero() {
        for nav in [Nav::Up, Nav::Down, Nav::PageUp, Nav::PageDown, Nav::Home, Nav::End] {
            assert_eq!(move_selection(0, 0, nav, 5), 0);
        }
    }

    #[test]
    fn shrinking_rows_keeps_selection_valid() {
        assert_eq!(clamp_selected(40, 10), 9);
        assert_eq!(clamp_selected(3, 10), 3);
        assert_eq!(clamp_selected(3, 0), 0);
        assert_eq!(move_selection(40, 10, Nav::Up, 5), 8);
    }

    #[test]
    fn page_is_one_less_than_visible_and_at_least_one() {
        assert_eq!(page_size(ROW_H * 10.0), 9);
        assert_eq!(page_size(ROW_H * 10.5), 9);
        assert_eq!(page_size(ROW_H * 2.0), 1);
        assert_eq!(page_size(0.0), 1);
    }

    #[test]
    fn scroll_target_minimal_and_centred() {
        let (h, s) = (100.0, 10.0);
        assert_eq!(scroll_target(0.0, h, s, 3, false), None);
        assert_eq!(scroll_target(0.0, h, s, 9, false), None);
        assert_eq!(scroll_target(0.0, h, s, 10, false), Some(10.0));
        assert_eq!(scroll_target(50.0, h, s, 2, false), Some(20.0));
        assert_eq!(scroll_target(0.0, h, s, 50, true), Some(455.0));
        assert_eq!(scroll_target(0.0, h, s, 1, true), Some(0.0));
    }

    #[test]
    fn shortens_from_the_left() {
        assert_eq!(shorten_left("abc", 5), "abc");
        assert_eq!(shorten_left("abcde", 5), "abcde");
        assert_eq!(shorten_left("abcdefghij", 8), "...fghij");
        assert_eq!(shorten_left("abcdefghij", 3), "...");
        assert_eq!(shorten_left("abcdefghij", 2), "ij");
        assert_eq!(shorten_left("abcdefghij", 0), "");
    }

    #[test]
    fn shortening_multibyte_does_not_panic() {
        let p = "Date_2026\\M\u{e9}ssier \u{4e2d}\u{6587}\\\u{1f52d}Target";
        for budget in 0..p.chars().count() + 3 {
            let s = shorten_left(p, budget);
            assert!(s.chars().count() <= budget.max(p.chars().count()));
            assert!(budget >= p.chars().count() || s.chars().count() == budget);
        }
        assert_eq!(shorten_left("\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}", 5), "...\u{e9}\u{e9}");
    }

    #[test]
    fn root_row_shows_dot() {
        assert_eq!(display_path(""), ".");
        assert_eq!(display_path("a\\b"), "a\\b");
    }
}
