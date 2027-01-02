//! Where the overlay stands beside the character. The picture's own bounds
//! change with every breath and gesture; a box someone types into must not.

use bevy_egui::egui;

/// How much of the character's height its top and bottom may move before
/// the overlay follows.
const SLACK: f32 = 0.05;

/// The rect to place the overlay by: `now`, the picture's bounds, without
/// the small movements since `held`, the last answer. Always centred on
/// `center_x`, where the character stands, whatever an arm reaches out to.
pub(crate) fn steady(held: Option<egui::Rect>, now: egui::Rect, center_x: f32) -> egui::Rect {
    let slack = now.height() * SLACK;
    let near = held.filter(|h| {
        (h.top() - now.top()).abs() <= slack && (h.bottom() - now.bottom()).abs() <= slack
    });
    let (top, bottom, width) = match near {
        // The furthest it reached: the bubble clears a halo that turns.
        Some(h) => (
            h.top().min(now.top()),
            h.bottom().max(now.bottom()),
            h.width(),
        ),
        None => (now.top(), now.bottom(), now.width()),
    };
    egui::Rect::from_min_max(
        egui::pos2(center_x - width / 2.0, top),
        egui::pos2(center_x + width / 2.0, bottom),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: f32, top: f32, right: f32, bottom: f32) -> egui::Rect {
        egui::Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom))
    }

    #[test]
    fn a_turning_halo_or_a_breath_moves_nothing_once_it_has_gone_round() {
        let mut held = None;
        for top in [40.0, 46.0, 38.0] {
            held = Some(steady(held, rect(100.0, top, 320.0, 632.0), 210.0));
        }
        let settled = held.unwrap();
        assert_eq!(settled, rect(100.0, 38.0, 320.0, 632.0));
        for top in [40.0, 46.0, 38.0, 44.0] {
            let next = steady(held, rect(100.0, top, 320.0, 631.0), 210.0);
            assert_eq!(next, settled);
        }
    }

    #[test]
    fn a_waving_arm_does_not_push_it_sideways() {
        let standing = steady(None, rect(100.0, 40.0, 320.0, 632.0), 210.0);
        let waving = steady(Some(standing), rect(45.0, 41.0, 320.0, 632.0), 210.0);
        assert_eq!(waving, standing);
        // Nor when the wave is the first that is seen.
        let first = steady(None, rect(45.0, 41.0, 320.0, 632.0), 210.0);
        assert_eq!(first.center().x, 210.0);
    }

    #[test]
    fn it_follows_a_large_movement_and_back() {
        let standing = steady(None, rect(100.0, 100.0, 320.0, 632.0), 210.0);
        let reaching = steady(Some(standing), rect(100.0, 20.0, 320.0, 632.0), 210.0);
        assert_eq!(reaching.top(), 20.0);
        let back = steady(Some(reaching), rect(100.0, 100.0, 320.0, 632.0), 210.0);
        assert_eq!(back.top(), 100.0);
    }
}
