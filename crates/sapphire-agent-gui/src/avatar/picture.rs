//! Showing the view: what it is asked for, the newest picture on screen and
//! where the avatar is in the window.

use std::sync::Arc;

use bevy::prelude::*;
use bevy::window::PrimaryWindow;
use bevy_egui::{EguiContexts, egui};
use sapphire_agent_core::AvatarConfig;
use sapphire_agent_core::render::{
    DisplayMode, FrameFormat, Framing, Look, VIEW_MAX_SIDE, ViewSpec, choose,
};

use super::view::{AvatarViewClient, Picture, ViewStatus};
use super::{ActiveRenderer, AvatarBounds, AvatarConfigState, RendererError};
use crate::chat::SyncRequested;
use crate::companion::{CompanionPrefs, CursorOverride};

/// The most pictures a second the window asks for.
const MAX_FPS: u32 = 30;

/// The picture on screen.
#[derive(Resource, Default)]
pub(crate) struct Shown {
    picture: Option<Picture>,
    /// `picture` as egui draws it, once uploaded.
    texture: Option<(Arc<egui::ColorImage>, egui::TextureHandle)>,
}

impl Shown {
    /// Whether something of the character shows; the placeholder stands in
    /// otherwise.
    pub(crate) fn draws(&self) -> bool {
        self.picture.as_ref().is_some_and(|p| !p.is_empty())
    }
}

/// Run condition: there is a picture to draw.
pub(crate) fn draws(shown: Res<Shown>) -> bool {
    shown.draws()
}

/// The size to have the avatar drawn in for a window of `physical` pixels:
/// at most [`VIEW_MAX_SIDE`] a side, the shape kept.
pub(crate) fn view_size(physical: UVec2) -> [u32; 2] {
    let longest = physical.max_element();
    let scale = (f64::from(VIEW_MAX_SIDE) / f64::from(longest.max(1))).min(1.0);
    let side = |len: u32| ((f64::from(len) * scale).round() as u32).max(1);
    [side(physical.x), side(physical.y)]
}

/// Where `picture` goes in `window`, both in points. One drawn for the
/// window's size fills it. One drawn for the size before keeps its shape,
/// centred and standing on the bottom edge, until the next one comes.
pub(crate) fn placed(picture: &Picture, window: egui::Rect) -> egui::Rect {
    let size = egui::vec2(picture.size[0] as f32, picture.size[1] as f32);
    let scale = (window.width() / size.x).min(window.height() / size.y);
    let origin = egui::pos2(
        window.center().x - size.x * scale / 2.0,
        window.bottom() - size.y * scale,
    );
    let [x, y, width, height] = picture.rect.map(|v| v as f32 * scale);
    egui::Rect::from_min_size(origin + egui::vec2(x, y), egui::vec2(width, height))
}

/// Where to look for the character at `bounds` to look at `cursor`: from
/// its eyes, about the middle of the top quarter, with a whole height away
/// being 1, and y up.
pub(crate) fn gaze(cursor: Vec2, bounds: Rect) -> [f32; 2] {
    let height = bounds.height();
    if height <= 0.0 {
        return [0.0, 0.0];
    }
    let eyes = Vec2::new(bounds.center().x, bounds.min.y + height / 8.0);
    let to = ((cursor - eyes) / height).clamp(Vec2::NEG_ONE, Vec2::ONE);
    // Not -0.0, which a still cursor would otherwise differ by.
    [to.x, 0.0 - to.y]
}

/// Why the avatar is not drawn, or not as it now is. None when there is
/// nothing to draw in `mode`, which is no failure.
fn problem(
    status: &ViewStatus,
    config: Option<&AvatarConfig>,
    mode: DisplayMode,
) -> Option<String> {
    match status {
        ViewStatus::Connecting | ViewStatus::Loading => None,
        ViewStatus::Loaded { problem, .. } => problem.clone(),
        ViewStatus::Unavailable { .. } if config.is_some_and(|c| choose(c, mode).is_none()) => None,
        ViewStatus::Unavailable { reason } | ViewStatus::Lost { reason } => Some(reason.clone()),
    }
}

/// Every frame: asks for the view the window wants.
pub(crate) fn want_view(
    client: Res<AvatarViewClient>,
    windows: Query<&Window, With<PrimaryWindow>>,
    prefs: Res<CompanionPrefs>,
) {
    let Ok(window) = windows.single() else {
        return;
    };
    let physical = window.physical_size();
    // A minimised window has no size; the view stays as it is.
    if physical.x == 0 || physical.y == 0 {
        return;
    }
    let [width, height] = view_size(physical);
    client.want(ViewSpec {
        width,
        height,
        framing: Framing::Full,
        mode: prefs.display_mode,
        background: None,
        max_fps: MAX_FPS,
        format: FrameFormat::RgbaLz4,
        revert_secs: prefs.revert_secs,
    });
}

/// Every frame: takes the newest picture and how the view stands. The
/// avatar having loaded, or not, is also when its config may have changed.
// A bevy system: each argument is a resource it reads or writes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn follow_view(
    client: Res<AvatarViewClient>,
    config: Res<AvatarConfigState>,
    prefs: Res<CompanionPrefs>,
    mut last: Local<Option<ViewStatus>>,
    mut shown: ResMut<Shown>,
    mut active: ResMut<ActiveRenderer>,
    mut error: ResMut<RendererError>,
    mut sync: ResMut<SyncRequested>,
) {
    let (status, picture) = (client.status(), client.newest());
    if last.as_ref() != Some(&status) {
        if matches!(
            status,
            ViewStatus::Loaded { .. } | ViewStatus::Unavailable { .. }
        ) {
            sync.0 = true;
        }
        *last = Some(status.clone());
    }
    let drawn = match &status {
        _ if picture.is_none() => None,
        ViewStatus::Loaded { renderer, .. } => Some(*renderer),
        // Still the picture from before.
        _ => active.0,
    };
    active.set_if_neq(ActiveRenderer(drawn));
    let why = problem(&status, config.config.as_ref(), prefs.display_mode);
    if error.0 != why {
        error.0 = why;
    }
    if picture.is_none() && shown.picture.is_some() {
        shown.texture = None;
    }
    shown.picture = picture;
}

/// Has the character look at the cursor. Only when that moved: the avatar
/// breathes, and its bounds with it, which is no reason to look elsewhere.
pub(crate) fn look_at_cursor(
    client: Res<AvatarViewClient>,
    windows: Query<&Window, With<PrimaryWindow>>,
    over: Res<CursorOverride>,
    bounds: Res<AvatarBounds>,
    mut last: Local<Option<Vec2>>,
) {
    let cursor = over.resolve(|| windows.single().ok()?.cursor_position());
    if cursor == *last {
        return;
    }
    *last = cursor;
    client.look(match (cursor, bounds.0) {
        (Some(cursor), Some(bounds)) => Look::At(gaze(cursor, bounds)),
        _ => Look::Ahead,
    });
}

/// Paints the picture beneath the overlay, as the placeholder is, and
/// reports where it is.
pub(crate) fn draw(
    mut contexts: EguiContexts,
    mut shown: ResMut<Shown>,
    mut bounds: ResMut<AvatarBounds>,
) {
    let Ok(ctx) = contexts.ctx_mut() else {
        return;
    };
    let Shown { picture, texture } = &mut *shown;
    let Some(picture) = picture else {
        return;
    };
    match texture {
        Some((image, _)) if Arc::ptr_eq(image, &picture.image) => {}
        Some((image, handle)) => {
            handle.set(Arc::clone(&picture.image), egui::TextureOptions::LINEAR);
            *image = Arc::clone(&picture.image);
        }
        None => {
            let handle = ctx.load_texture(
                "avatar",
                Arc::clone(&picture.image),
                egui::TextureOptions::LINEAR,
            );
            *texture = Some((Arc::clone(&picture.image), handle));
        }
    }
    let Some((_, handle)) = texture else {
        return;
    };
    let at = placed(picture, ctx.content_rect());
    egui::Area::new(egui::Id::unique("avatar_picture"))
        .order(egui::Order::Background)
        // Not egui's to click: the gestures hit-test `AvatarBounds`.
        .interactable(false)
        .fixed_pos(at.min)
        .show(ctx, |ui| {
            ui.painter().image(
                handle.id(),
                at,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        });
    bounds.follow(at);
}

#[cfg(test)]
mod tests {
    use sapphire_agent_core::render::Renderer;

    use super::*;

    fn picture(size: [u32; 2], rect: [u32; 4]) -> Picture {
        let pixels = vec![egui::Color32::WHITE; (rect[2] * rect[3]) as usize];
        Picture {
            size,
            rect,
            image: Arc::new(egui::ColorImage::new(
                [rect[2] as usize, rect[3] as usize],
                pixels,
            )),
        }
    }

    fn window(width: f32, height: f32) -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height))
    }

    #[test]
    fn a_picture_lands_where_it_was_drawn() {
        let picture = picture([600, 900], [150, 90, 300, 810]);
        assert_eq!(
            placed(&picture, window(300.0, 450.0)),
            egui::Rect::from_min_max(egui::pos2(75.0, 45.0), egui::pos2(225.0, 450.0))
        );
    }

    #[test]
    fn a_picture_of_the_old_size_keeps_its_shape() {
        let picture = picture([600, 900], [150, 90, 300, 810]);
        // Half the size both ways, 50 points in on either side.
        assert_eq!(
            placed(&picture, window(400.0, 450.0)),
            egui::Rect::from_min_max(egui::pos2(125.0, 45.0), egui::pos2(275.0, 450.0))
        );
        // A taller window leaves the room above it: it stands on the edge.
        let at = placed(&picture, window(300.0, 900.0));
        assert_eq!((at.width(), at.height()), (150.0, 405.0));
        assert_eq!(at.bottom(), 900.0);
    }

    #[test]
    fn a_big_window_is_capped() {
        assert_eq!(view_size(UVec2::new(420, 640)), [420, 640]);
        assert_eq!(view_size(UVec2::new(4096, 2048)), [2048, 1024]);
        assert_eq!(view_size(UVec2::new(1000, 4096)), [500, 2048]);
        assert_eq!(view_size(UVec2::new(1, 9000)), [1, 2048]);
        assert_eq!(view_size(UVec2::ZERO), [1, 1]);
    }

    #[test]
    fn gaze_follows_the_cursor_and_is_clamped() {
        // The eyes: the middle of the top quarter, (100, 150).
        let bounds = Rect::new(50.0, 100.0, 150.0, 500.0);
        assert_eq!(gaze(Vec2::new(100.0, 150.0), bounds), [0.0, 0.0]);
        assert_eq!(gaze(Vec2::new(300.0, 150.0), bounds), [0.5, 0.0]);
        assert_eq!(gaze(Vec2::new(100.0, 350.0), bounds), [0.0, -0.5]);
        assert_eq!(gaze(Vec2::new(-9000.0, -9000.0), bounds), [-1.0, 1.0]);
        assert_eq!(gaze(Vec2::new(3.0, 3.0), Rect::default()), [0.0, 0.0]);
    }

    #[test]
    fn what_shows_follows_the_view() {
        let vrm = AvatarConfig {
            vrm: Some(Default::default()),
            ..Default::default()
        };
        let empty = AvatarConfig::default();
        let unavailable = ViewStatus::Unavailable {
            reason: "no GPU".into(),
        };
        let auto = DisplayMode::Auto;
        assert_eq!(
            problem(&unavailable, Some(&vrm), auto).as_deref(),
            Some("no GPU")
        );
        // Nothing to draw is no failure to draw.
        assert_eq!(problem(&unavailable, Some(&empty), auto), None);
        assert_eq!(problem(&ViewStatus::Loading, Some(&vrm), auto), None);
        let stale = ViewStatus::Loaded {
            renderer: Renderer::Vrm,
            problem: Some("bad file".into()),
        };
        assert_eq!(
            problem(&stale, Some(&vrm), auto).as_deref(),
            Some("bad file")
        );
    }

    #[test]
    fn the_placeholder_stands_in_without_a_picture() {
        let mut shown = Shown::default();
        assert!(!shown.draws());
        shown.picture = Some(picture([600, 900], [0, 0, 0, 0]));
        assert!(!shown.draws(), "a picture with nothing in it");
        shown.picture = Some(picture([600, 900], [0, 0, 2, 2]));
        assert!(shown.draws());
    }

    #[test]
    fn bounds_follow_the_picture() {
        let mut bounds = AvatarBounds::default();
        bounds.follow(placed(
            &picture([600, 900], [150, 90, 300, 810]),
            window(300.0, 450.0),
        ));
        assert_eq!(bounds.0, Some(Rect::new(75.0, 45.0, 225.0, 450.0)));
    }
}
