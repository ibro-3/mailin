//! Shared decision logic for incremental list paging.
//!
//! Both front-ends show a bounded number of message rows and fetch the next
//! page when the user scrolls close to the end. Keeping the threshold rule
//! here makes it unit-testable without a display (the front-ends only wire
//! it to their scroll widgets).

/// Whether a scrolled list should fetch its next page.
///
/// `remaining` is the distance in viewport units from the bottom of the
/// scrolled content to the bottom of the viewport; `threshold` is how close
/// the user must be (typically half a viewport). A negative `remaining`
/// means the list is already past its end and must not trigger a fetch.
pub fn should_load_next_page(remaining: f64, threshold: f64, has_more: bool) -> bool {
    has_more && remaining.is_finite() && (0.0..=threshold).contains(&remaining)
}

/// Distance from the bottom of a scrolled view, in viewport units.
///
/// Returns `None` for a degenerate adjustment (no page size) so callers do
/// not divide by zero or page on a list that has nothing to scroll.
pub fn remaining_viewports(offset: f64, page_size: f64, content_size: f64) -> Option<f64> {
    if !page_size.is_finite() || page_size <= 0.0 {
        return None;
    }
    Some((content_size - offset - page_size) / page_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_when_close_to_the_end() {
        assert!(should_load_next_page(0.25, 0.5, true));
        assert!(should_load_next_page(0.0, 0.5, true));
        assert!(should_load_next_page(0.5, 0.5, true));
    }

    #[test]
    fn does_not_load_early_or_without_more_pages() {
        assert!(!should_load_next_page(0.75, 0.5, true));
        assert!(!should_load_next_page(0.1, 0.5, false));
    }

    #[test]
    fn ignores_degenerate_and_negative_remainders() {
        assert!(!should_load_next_page(-1.0, 0.5, true));
        assert!(!should_load_next_page(f64::NAN, 0.5, true));
        assert!(!should_load_next_page(f64::INFINITY, 0.5, true));
    }

    #[test]
    fn remaining_viewports_normalises_scroll_geometry() {
        assert_eq!(remaining_viewports(0.0, 100.0, 1000.0), Some(9.0));
        assert_eq!(remaining_viewports(900.0, 100.0, 1000.0), Some(0.0));
        assert_eq!(remaining_viewports(950.0, 100.0, 1000.0), Some(-0.5));
        assert_eq!(remaining_viewports(0.0, 0.0, 1000.0), None);
    }
}
