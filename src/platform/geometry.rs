use crate::config::Position;

/// Keep coordinates inside the work area, including negative monitor origins.
pub(super) fn place(
    work: (i32, i32, i32, i32),
    size: (i32, i32),
    margin: i32,
    position: Position,
) -> (i32, i32) {
    let (left, top, right, bottom) = work;
    let free_x = right.saturating_sub(left).saturating_sub(size.0).max(0);
    let free_y = bottom.saturating_sub(top).saturating_sub(size.1).max(0);
    let margin_x = margin.clamp(0, free_x / 2);
    let margin_y = margin.clamp(0, free_y / 2);
    let x = match position {
        Position::TopLeft | Position::BottomLeft => margin_x,
        Position::TopRight | Position::BottomRight => free_x - margin_x,
        _ => free_x / 2,
    };
    let y = match position {
        Position::BottomCenter | Position::BottomLeft | Position::BottomRight => free_y - margin_y,
        _ => margin_y,
    };
    (left.saturating_add(x), top.saturating_add(y))
}

/// Whether a screen point is in the hover zone: the top two physical rows of a
/// monitor, within `half_width` of its horizontal centre.
pub(super) fn in_hover_zone(
    monitor: (i32, i32, i32, i32),
    point: (i32, i32),
    half_width: i32,
) -> bool {
    let (left, top, right, _) = monitor;
    let centre = left + (right - left) / 2;
    point.1 >= top && point.1 <= top + 1 && (point.0 - centre).abs() <= half_width
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hover_zone_is_top_centre_of_each_monitor() {
        let monitor = (-1920, 0, 0, 1080);
        assert!(in_hover_zone(monitor, (-960, 0), 226));
        assert!(in_hover_zone(monitor, (-1186, 1), 226));
        assert!(!in_hover_zone(monitor, (-1187, 0), 226));
        assert!(!in_hover_zone(monitor, (-960, 2), 226));
        assert!(!in_hover_zone(monitor, (-960, -1), 226));
    }
    #[test]
    fn respects_taskbar_work_area_and_negative_monitor_origin() {
        assert_eq!(
            place((-1920, 40, 0, 1080), (452, 196), 20, Position::TopCenter),
            (-1186, 60)
        );
        assert_eq!(
            place((-1920, 40, 0, 1080), (452, 196), 20, Position::BottomRight),
            (-472, 864)
        );
    }
    #[test]
    fn clamps_margins_on_small_work_areas() {
        assert_eq!(
            place((0, 0, 500, 220), (452, 196), 200, Position::TopLeft),
            (24, 12)
        );
        assert_eq!(
            place((0, 0, 300, 100), (452, 196), 20, Position::TopCenter),
            (0, 0)
        );
    }
}
