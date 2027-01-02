//! The companion's avatar. The agent draws it; this shows the pictures.
//!
//! - [`view`]: keeps a view open at the agent and reads its pictures.
//! - [`picture`]: what the view is asked for, and the newest picture on
//!   screen, painted by egui in `Order::Background`, beneath the overlay.
//! - [`placeholder`]: the silhouette that stands in when there is none.
//! - [`config`]: the avatar's config for the settings page, and the page's
//!   changes to it.
//!
//! **Bounds timing.** The gestures and click-through hit-test
//! [`AvatarBounds`] in the egui pass (`PostUpdate`), so the picture and the
//! placeholder write them in `EguiPrimaryContextPass` before
//! `companion::pointer_input`. There is no frame of lag to allow for.
//!
//! **Frame pacing.** The GUI runs under `WinitSettings::desktop_app()`: a
//! frame comes only on input, a [`crate::Waker`] call or a redraw request.
//! Each new picture wakes it once, so a still avatar draws no frames.

pub mod config;
pub(crate) mod default_install;
pub(crate) mod picture;
pub mod placeholder;
pub mod view;

use bevy::prelude::*;
use bevy_egui::{EguiGlobalSettings, EguiPrimaryContextPass, PrimaryEguiContext, egui};
use sapphire_agent_core::render::Renderer;

use crate::chat::{ChatBridge, SyncRequested};
use crate::companion::{CompanionPrefs, CursorOverride};
pub use config::{AvatarConfigState, AvatarEditor, AvatarOps, ConfigSync, OpTicket, OpsStatus};
pub(crate) use config::{drain_sync, poll_sync};
pub(crate) use default_install::{DefaultAvatar, Flow};
pub use sapphire_agent_core::render::DisplayMode;
pub use view::{AvatarViewClient, ViewStatus};

/// What the agent draws the avatar on screen with; `None` while the
/// placeholder stands in.
#[derive(Resource, Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveRenderer(pub Option<Renderer>);

/// Where the avatar is on screen, in logical window pixels with the origin
/// at the top left: the space egui's points are in. Gestures and click
/// pass-through hit-test against it. `None` until something is drawn.
#[derive(Resource, Default, Clone, Copy)]
pub struct AvatarBounds(pub Option<Rect>);

impl AvatarBounds {
    fn follow(&mut self, at: egui::Rect) {
        self.0 = Some(Rect::new(at.min.x, at.min.y, at.max.x, at.max.y));
    }
}

/// Why the agent cannot draw the avatar, for the settings page and the
/// speech bubble. It may be set while a picture shows: the one from before
/// the avatar changed into something that cannot be drawn.
#[derive(Resource, Default)]
pub struct RendererError(pub Option<String>);

/// Marks the GUI's own camera, the one carrying the primary egui context.
#[derive(Component)]
pub struct UiCamera;

/// The avatar and the GUI's camera. Add it after `bevy_egui::EguiPlugin`;
/// [`crate::AgentGuiPlugin`] does.
pub struct AvatarPlugin;

impl Plugin for AvatarPlugin {
    fn build(&self, app: &mut App) {
        // The GUI's camera carries the primary egui context.
        match app.world_mut().get_resource_mut::<EguiGlobalSettings>() {
            Some(mut settings) => settings.auto_create_primary_context = false,
            None => {
                app.insert_resource(EguiGlobalSettings {
                    auto_create_primary_context: false,
                    ..default()
                });
            }
        }
        app.init_resource::<ActiveRenderer>()
            .init_resource::<AvatarBounds>()
            .init_resource::<RendererError>()
            .init_resource::<AvatarConfigState>()
            .init_resource::<picture::Shown>()
            // The defaults until `CompanionPlugin` loads the saved ones, or
            // for good in an app without it.
            .init_resource::<CompanionPrefs>()
            // Likewise.
            .init_resource::<CursorOverride>()
            .add_systems(Startup, spawn_ui_camera)
            .add_systems(
                Update,
                (
                    picture::want_view,
                    picture::follow_view,
                    picture::look_at_cursor,
                )
                    .chain()
                    .before(poll_sync)
                    // Inserted with the bridge by `AgentGuiPlugin`.
                    .run_if(resource_exists::<AvatarViewClient>)
                    .run_if(resource_exists::<SyncRequested>),
            )
            // Before the fetch it may ask for.
            .add_systems(
                Update,
                default_install::drive_default_avatar
                    .before(poll_sync)
                    .run_if(resource_exists::<DefaultAvatar>)
                    .run_if(resource_exists::<ChatBridge>)
                    .run_if(resource_exists::<SyncRequested>),
            )
            // After the finished fetches land, so the loading screen leaves
            // in that frame.
            .add_systems(
                Update,
                default_install::finish_default_reload
                    .after(drain_sync)
                    .run_if(resource_exists::<DefaultAvatar>),
            )
            .add_systems(
                EguiPrimaryContextPass,
                (
                    picture::draw.run_if(picture::draws),
                    placeholder::draw.run_if(not(picture::draws)),
                )
                    // In the theme the settings just applied, and before the
                    // gestures hit-test against the bounds they report. The
                    // overlay's areas are above `Order::Background`, so it
                    // paints over them either way.
                    .after(crate::settings::follow)
                    .before(crate::companion::pointer_input),
            );
    }
}

/// The GUI's camera: egui, the avatar included, is all it draws, over the
/// app's `ClearColor`.
fn spawn_ui_camera(mut commands: Commands) {
    commands.spawn((Camera2d, PrimaryEguiContext, UiCamera));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_avatar_plugin_runs_without_the_companion_plugin() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AvatarPlugin));
        app.update();
        assert!(app.world().contains_resource::<CompanionPrefs>());
        assert!(app.world().contains_resource::<CursorOverride>());
        assert_eq!(
            *app.world().resource::<ActiveRenderer>(),
            ActiveRenderer(None)
        );
    }
}
