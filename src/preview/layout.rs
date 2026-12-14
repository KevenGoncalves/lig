use std::ops::Range;

use crate::popup::Rect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    Right,
    Left,
    Above,
    Below,
}

pub const MIN_SIDE_COLUMNS: u16 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub frame: Rect,
    pub position: Position,
}

impl Placement {
    pub fn expanded(self) -> bool {
        matches!(self.position, Position::Above | Position::Below)
    }

    pub fn framed(self) -> bool {
        self.frame.width >= 3 && self.frame.height >= 3
    }

    pub fn content(self) -> Rect {
        let Rect { row, col, height, width } = self.frame;
        let border = u16::from(self.framed());
        Rect { row: row + border, col: col + border, height: height - 2 * border, width: width - 2 * border }
    }

    pub fn fit_width(mut self, columns: u16) -> Self {
        let border = 2 * u16::from(self.framed());
        let width = columns.max(1).saturating_add(border).min(self.frame.width);
        if self.position == Position::Left {
            self.frame.col += self.frame.width - width;
        }
        self.frame.width = width;
        self
    }
}

pub fn side(menu: Rect, cols: u16) -> Option<(Position, u16)> {
    let right = cols.saturating_sub(menu.col.saturating_add(menu.width));
    let (side, width) = if right >= menu.col { (Position::Right, right) } else { (Position::Left, menu.col) };
    (width >= MIN_SIDE_COLUMNS).then_some((side, width))
}

#[derive(Debug, PartialEq, Eq)]
pub struct Band {
    pub rows: Range<u16>,
    pub above: bool,
}

impl Band {
    pub fn height(&self) -> u16 {
        self.rows.end.saturating_sub(self.rows.start)
    }

    pub fn next_to_prompt(&self, height: u16) -> u16 {
        if self.above { self.rows.end - height } else { self.rows.start }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WideOrder {
    PreviewAbove,
    MenuAbove,
    BothBelow,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Wide {
    Fit { menu: u16, preview: Placement, order: WideOrder },
    Scroll { rows: u16, order: WideOrder },
    Hidden,
}

pub fn expanded(
    (screen_rows, cols): (u16, u16),
    known_from: u16,
    prompt: Range<u16>,
    target: u16,
    menu_height: u16,
    previous: Option<WideOrder>,
    may_scroll: bool,
) -> Wide {
    use WideOrder::{BothBelow, MenuAbove, PreviewAbove};

    let above = Band { rows: known_from..prompt.start, above: true };
    let below = Band { rows: prompt.end.max(known_from)..screen_rows, above: false };
    let upper = above.height();
    let lower = below.height();
    let missing_menu_rows = menu_height.saturating_sub(lower);
    // Making room for the menu can shorten an upper preview that just fit before scrolling.
    let keep_upper =
        previous == Some(PreviewAbove) && lower == menu_height && upper.saturating_add(menu_height) >= target;
    let menu_fits_below = missing_menu_rows == 0 || (may_scroll && missing_menu_rows < prompt.start);
    let order = if upper > 0 && (upper >= target || keep_upper) && menu_fits_below {
        PreviewAbove
    } else if upper >= menu_height {
        MenuAbove
    } else {
        BothBelow
    };
    let (wanted_below, max_scroll) = match order {
        PreviewAbove => (menu_height, missing_menu_rows),
        MenuAbove => (target, prompt.start - menu_height),
        BothBelow => (target.saturating_add(menu_height), prompt.start),
    };
    let scroll = if may_scroll { wanted_below.saturating_sub(lower).min(max_scroll) } else { 0 };
    if order == BothBelow && lower.saturating_add(scroll) <= menu_height {
        return Wide::Hidden;
    }
    if scroll > 0 {
        return Wide::Scroll { rows: scroll, order };
    }
    let (menu, row, height, position) = match order {
        PreviewAbove => {
            let height = upper.min(target);
            (below.rows.start, above.next_to_prompt(height), height, Position::Above)
        }
        MenuAbove if lower > 0 => {
            let height = lower.min(target);
            (above.next_to_prompt(menu_height), below.rows.start, height, Position::Below)
        }
        BothBelow => {
            let height = (lower - menu_height).min(target);
            (below.rows.start, below.rows.start + menu_height, height, Position::Below)
        }
        _ => return Wide::Hidden,
    };
    Wide::Fit { menu, preview: Placement { frame: Rect { row, col: 0, height, width: cols }, position }, order }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Rows {
    Fit(Band),
    Scroll(u16),
    Hidden,
}

pub fn rows(
    screen_rows: u16,
    known_from: u16,
    prompt: Range<u16>,
    minimum: u16,
    target: u16,
    prefer_above: bool,
    may_scroll: bool,
) -> Rows {
    let above = Band { rows: known_from..prompt.start, above: true };
    let below = Band { rows: prompt.end.max(known_from)..screen_rows, above: false };
    let target = target.max(minimum);
    let scroll = target.saturating_sub(below.height()).min(prompt.start);
    let after_scroll = below.height().saturating_add(scroll);
    let bands = if prefer_above { [above, below] } else { [below, above] };
    let mut best = None;
    for band in bands {
        if band.height() >= target {
            return Rows::Fit(band);
        }
        if band.height() >= minimum && best.as_ref().is_none_or(|old: &Band| band.height() > old.height()) {
            best = Some(band);
        }
    }
    if may_scroll
        && scroll > 0
        && after_scroll >= minimum
        && best.as_ref().is_none_or(|band| after_scroll > band.height())
    {
        return Rows::Scroll(scroll);
    }
    best.map_or(Rows::Hidden, Rows::Fit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_preview_prefers_the_upper_band_and_keeps_menu_on_the_other_side() {
        let Wide::Fit { menu, preview, order } = expanded((30, 320), 2, 15..18, 10, 3, None, true) else {
            panic!("no rows")
        };
        assert_eq!((menu, order), (18, WideOrder::PreviewAbove));
        assert_eq!(preview.frame, Rect { row: 5, col: 0, height: 10, width: 320 });
        let Wide::Fit { menu, preview, order } = expanded((30, 14), 12, 15..18, 10, 3, None, true) else {
            panic!("no rows")
        };
        assert_eq!((menu, order), (12, WideOrder::MenuAbove));
        assert_eq!(preview.frame, Rect { row: 18, col: 0, height: 10, width: 14 });
    }

    #[test]
    fn wide_preview_keeps_the_upper_band_after_scrolling_for_the_menu() {
        let order = WideOrder::PreviewAbove;
        assert_eq!(expanded((12, 80), 0, 10..12, 10, 3, None, true), Wide::Scroll { rows: 3, order });
        assert_eq!(expanded((14, 80), 0, 10..12, 10, 3, None, true), Wide::Scroll { rows: 1, order });
        assert_eq!(expanded((12, 80), 0, 10..12, 10, 1, None, true), Wide::Scroll { rows: 1, order });
        let Wide::Fit { menu, preview, order: actual } = expanded((12, 80), 0, 7..9, 10, 3, Some(order), false) else {
            panic!("no rows")
        };
        assert_eq!((menu, actual), (9, order));
        assert_eq!(preview.frame, Rect { row: 0, col: 0, height: 7, width: 80 });
    }

    #[test]
    fn wide_preview_can_scroll_for_the_preview_or_put_both_panes_below() {
        assert_eq!(
            expanded((12, 80), 7, 10..12, 10, 3, None, true),
            Wide::Scroll { rows: 7, order: WideOrder::MenuAbove },
        );
        let Wide::Fit { menu, preview, order } = expanded((20, 80), 5, 5..7, 10, 3, None, true) else {
            panic!("no rows")
        };
        assert_eq!((menu, order), (7, WideOrder::BothBelow));
        assert_eq!(preview.frame.row, 10);
        assert_eq!(expanded((5, 80), 0, 1..3, 10, 3, None, true), Wide::Hidden);
    }

    #[test]
    fn scroll_creates_only_the_missing_rows_and_keeps_the_prompt_on_screen() {
        assert_eq!(rows(24, 19, 20..22, 3, 10, false, true), Rows::Scroll(8));
        assert_eq!(rows(7, 2, 3..6, 2, 11, true, true), Rows::Scroll(3));
        assert_eq!(rows(7, 0, 0..6, 2, 11, true, true), Rows::Hidden);
        assert_eq!(rows(7, 0, 0..4, 2, 11, true, false), Rows::Fit(Band { rows: 4..7, above: false }));
    }

    #[test]
    fn side_prefers_more_room_and_breaks_ties_to_the_right() {
        let menu = |col| Rect { row: 3, col, width: 30, height: 4 };
        assert_eq!(side(menu(42), 100), Some((Position::Left, 42)));
        assert_eq!(side(menu(28), 100), Some((Position::Right, 42)));
        assert_eq!(side(menu(31), 92), Some((Position::Right, 31)));
        assert_eq!(side(menu(42), 91), Some((Position::Left, 42)));
        assert_eq!(side(menu(20), 69), Some((Position::Left, 20)));
        assert_eq!(side(menu(19), 68), None);
    }

    #[test]
    fn shrinking_a_left_preview_leaves_it_flush_with_the_menu() {
        let placement = Placement { frame: Rect { row: 3, col: 4, height: 10, width: 24 }, position: Position::Left };
        let fitted = placement.fit_width(4);
        assert_eq!(fitted.frame, Rect { row: 3, col: 22, height: 10, width: 6 });
        assert_eq!(fitted.content().height, 8);
    }
}
