//! The "Character" page of the settings (spec §7, §9): how the companion
//! is drawn on this device, and a section for each kind of avatar
//! ([`panels`]).
//!
//! [`Settings`](sapphire_framework_gui::Settings) owns its pages as plain
//! trait objects, so the page ([`CharacterPage`]) shares a
//! [`CharacterModel`] with bevy through a mutex. [`refresh`] copies the
//! resources into the model every frame and hands back what the page edited.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bevy::prelude::*;
use bevy_egui::egui;
use sapphire_agent_core::AvatarConfig;
use sapphire_agent_core::render::{Renderer, choose};
use sapphire_framework_gui::SettingsSection;

use super::panels::{self, PanelContext, RendererPanel};
use super::{CompanionPrefs, FilePicker};
use crate::avatar::{
    ActiveRenderer, AvatarConfigState, AvatarOps, DefaultAvatar, DisplayMode, Flow, OpsStatus,
    RendererError,
};

/// The display mode whose button is marked "(in use)" while `active`
/// draws; none while the placeholder stands in.
fn in_use(active: ActiveRenderer) -> Option<DisplayMode> {
    Some(match active.0? {
        Renderer::Vrm => DisplayMode::Vrm,
        Renderer::Puppet | Renderer::Sprite => DisplayMode::TwoD,
    })
}

/// The heading of `panel`'s section, marked while it is what `active` draws
/// with.
fn heading(panel: &dyn RendererPanel, active: ActiveRenderer) -> String {
    let mark = if active.0 == Some(panel.renderer()) {
        " (in use)"
    } else {
        ""
    };
    format!("{}{mark}", panel.title())
}

/// What the page shows and edits, apart from egui and bevy.
pub(crate) struct CharacterModel {
    prefs: CompanionPrefs,
    edited: bool,
    config: Option<AvatarConfig>,
    canvas: Option<(String, UVec2)>,
    generation: Option<u64>,
    /// The renderer's error.
    error: Option<String>,
    /// Why the latest sync of the avatar failed.
    sync_error: Option<String>,
    active: ActiveRenderer,
    /// The default avatar's flow offers "Get the default avatar".
    offer_default: bool,
    /// The page's "Get the default avatar" was clicked, until
    /// [`Self::take_default_request`].
    default_requested: bool,
    /// `None` only in a `Default` model, which has no agent and no panels
    /// to draw; the page's model always has one.
    ops: Option<AvatarOps>,
    /// Likewise.
    file_picker: Option<FilePicker>,
    panels: Vec<Box<dyn RendererPanel>>,
}

impl Default for CharacterModel {
    fn default() -> Self {
        Self {
            prefs: CompanionPrefs::default(),
            edited: false,
            config: None,
            canvas: None,
            generation: None,
            error: None,
            sync_error: None,
            active: ActiveRenderer(None),
            offer_default: false,
            default_requested: false,
            ops: None,
            file_picker: None,
            panels: Vec::new(),
        }
    }
}

impl CharacterModel {
    pub(crate) fn new(ops: AvatarOps, file_picker: FilePicker) -> Self {
        Self {
            ops: Some(ops),
            file_picker: Some(file_picker),
            panels: panels::all(),
            ..Self::default()
        }
    }

    /// Changes the prefs as the page does; remembered until
    /// [`Self::take_prefs_edit`] if they differ.
    pub(crate) fn edit_prefs(&mut self, edit: impl FnOnce(&mut CompanionPrefs)) {
        let before = self.prefs.clone();
        edit(&mut self.prefs);
        if self.prefs != before {
            self.edited = true;
        }
    }

    /// The prefs as the page left them, once after each edit.
    pub(crate) fn take_prefs_edit(&mut self) -> Option<CompanionPrefs> {
        std::mem::take(&mut self.edited).then(|| self.prefs.clone())
    }

    /// Whether "Get the default avatar" was clicked, once after each click.
    pub(crate) fn take_default_request(&mut self) -> bool {
        std::mem::take(&mut self.default_requested)
    }

    /// Copies what the page displays from the resources. A pending edit
    /// is not overwritten by the prefs it came from.
    pub(crate) fn refresh(
        &mut self,
        prefs: &CompanionPrefs,
        avatar: &AvatarConfigState,
        error: Option<&str>,
        active: ActiveRenderer,
        default_flow: &Flow,
    ) {
        if !self.edited && self.prefs != *prefs {
            self.prefs = prefs.clone();
        }
        if self.generation != Some(avatar.generation) {
            self.generation = Some(avatar.generation);
            self.config.clone_from(&avatar.config);
            self.canvas.clone_from(&avatar.canvas);
        }
        if self.error.as_deref() != error {
            self.error = error.map(str::to_owned);
        }
        if self.sync_error != avatar.error {
            self.sync_error.clone_from(&avatar.error);
        }
        self.active = active;
        self.offer_default = *default_flow == (Flow::Done { offer: true });
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        ui.heading("Character");

        let mut prefs = self.prefs.clone();
        let used = in_use(self.active);
        ui.label("Display mode");
        ui.horizontal(|ui| {
            for (mode, label) in [
                (DisplayMode::Auto, "Auto"),
                (DisplayMode::Vrm, "3D"),
                (DisplayMode::TwoD, "2D"),
            ] {
                ui.radio_value(&mut prefs.display_mode, mode, label);
                if used == Some(mode) {
                    ui.weak("(in use)");
                }
            }
        });
        ui.add(
            egui::Slider::new(&mut prefs.revert_secs, 5..=600)
                .suffix(" s")
                .text("Revert after"),
        );
        if self.offer_default && ui.button("Get the default avatar").clicked() {
            self.default_requested = true;
            // The next frame hands it over and shows the loading screen.
            ui.ctx().request_repaint();
        }
        ui.checkbox(&mut prefs.show_buttons, "Show buttons");
        if prefs != self.prefs {
            self.edit_prefs(|p| *p = prefs);
            // An idle window draws no further frame to apply and save it.
            ui.ctx().request_repaint();
        }

        if let Some(error) = &self.sync_error {
            ui.colored_label(
                ui.visuals().error_fg_color,
                format!("Cannot fetch the character from the agent: {error}"),
            );
        }
        // Beside the section it is about, if that is known.
        let about = self
            .config
            .as_ref()
            .and_then(|config| choose(config, self.prefs.display_mode));
        let error = self
            .error
            .as_ref()
            .map(|error| format!("Cannot draw the character: {error}"));
        if about.is_none()
            && let Some(error) = &error
        {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if let Some(ops) = &self.ops {
            let OpsStatus { busy, errors } = ops.status();
            if busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Working…");
                });
            }
            for (source, error) in errors {
                ui.horizontal(|ui| {
                    ui.colored_label(ui.visuals().error_fg_color, format!("{source}: {error}"));
                    if ui.small_button("Dismiss").clicked() {
                        ops.dismiss(source);
                    }
                });
            }
        }

        ui.separator();
        let Self {
            config,
            canvas,
            ops,
            file_picker,
            panels,
            active,
            ..
        } = self;
        let (Some(ops), Some(file_picker)) = (ops.as_ref(), file_picker.as_ref()) else {
            return;
        };
        for panel in panels {
            egui::CollapsingHeader::new(heading(panel.as_ref(), *active))
                .id_salt(panel.title())
                .show(ui, |ui| {
                    let mut cx = PanelContext {
                        config: config.as_ref(),
                        canvas: canvas.as_ref(),
                        ops,
                        file_picker,
                    };
                    panel.ui(ui, &mut cx);
                });
            if about == Some(panel.renderer())
                && let Some(error) = &error
            {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        }
    }
}

/// The model [`CharacterPage`] and [`refresh`] share.
#[derive(Resource, Clone)]
pub(crate) struct CharacterShared(Arc<Mutex<CharacterModel>>);

impl CharacterShared {
    pub(crate) fn new(model: CharacterModel) -> Self {
        Self(Arc::new(Mutex::new(model)))
    }

    pub(crate) fn page(&self) -> CharacterPage {
        CharacterPage {
            model: Arc::clone(&self.0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, CharacterModel> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The settings page.
pub(crate) struct CharacterPage {
    model: Arc<Mutex<CharacterModel>>,
}

impl SettingsSection for CharacterPage {
    fn label(&self, _ctx: &egui::Context) -> String {
        "Character".to_owned()
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        self.model
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ui(ui);
    }
}

/// Every frame: hands the page's edits to the prefs (and its "Get the
/// default avatar" to the flow) and shows the page the resources as they
/// are. Writes the prefs only when the page edited them.
pub(crate) fn refresh(
    shared: Res<CharacterShared>,
    mut prefs: ResMut<CompanionPrefs>,
    avatar: Res<AvatarConfigState>,
    error: Res<RendererError>,
    active: Res<ActiveRenderer>,
    mut default_avatar: ResMut<DefaultAvatar>,
) {
    let mut model = shared.lock();
    if let Some(edited) = model.take_prefs_edit() {
        *prefs = edited;
    }
    if model.take_default_request() {
        default_avatar.get();
    }
    model.refresh(
        &prefs,
        &avatar,
        error.0.as_deref(),
        *active,
        default_avatar.flow(),
    );
}

/// Turns an op's request for a sync into [`crate::chat::SyncRequested`].
pub(crate) fn request_sync_after_ops(
    ops: Res<AvatarOps>,
    mut requested: ResMut<crate::chat::SyncRequested>,
) {
    if ops.take_sync_request() {
        requested.0 = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_keeps_a_pending_edit_and_picks_up_new_prefs_when_idle() {
        let (assets, active) = (AvatarConfigState::default(), ActiveRenderer(None));
        let mut model = CharacterModel::default();

        model.edit_prefs(|p| p.revert_secs = 90);
        let older = CompanionPrefs::default();
        model.refresh(&older, &assets, None, active, &Flow::new());
        assert_eq!(model.prefs.revert_secs, 90, "the pending edit stays");
        assert!(model.take_prefs_edit().is_some());

        let newer = CompanionPrefs {
            show_buttons: true,
            ..CompanionPrefs::default()
        };
        model.refresh(&newer, &assets, None, active, &Flow::new());
        assert_eq!(model.prefs, newer, "idle, the resource's prefs show");
        assert_eq!(model.take_prefs_edit(), None);
    }

    #[test]
    fn the_page_shows_why_the_avatar_did_not_sync() {
        let mut model = CharacterModel::default();
        let mut assets = AvatarConfigState::default();
        assets.apply(Err(anyhow::anyhow!("offline")));
        model.refresh(
            &CompanionPrefs::default(),
            &assets,
            None,
            ActiveRenderer(None),
            &Flow::new(),
        );
        assert_eq!(model.sync_error.as_deref(), Some("offline"));

        assets.apply(Ok(Default::default()));
        model.refresh(
            &CompanionPrefs::default(),
            &assets,
            None,
            ActiveRenderer(None),
            &Flow::new(),
        );
        assert_eq!(model.sync_error, None, "a sync that succeeds clears it");
    }

    #[test]
    fn prefs_edited_on_the_page_reach_the_resource() {
        let mut model = CharacterModel::default();
        assert_eq!(model.take_prefs_edit(), None);

        model.edit_prefs(|p| p.revert_secs = 90);
        let edited = model.take_prefs_edit().expect("the edit is handed over");
        assert_eq!(edited.revert_secs, 90);
        assert_eq!(model.take_prefs_edit(), None, "once");
    }

    #[test]
    fn the_page_offers_the_default_avatar_only_when_the_flow_does() {
        let mut model = CharacterModel::default();
        let (prefs, assets) = (CompanionPrefs::default(), AvatarConfigState::default());
        let active = ActiveRenderer(None);
        model.refresh(&prefs, &assets, None, active, &Flow::Done { offer: false });
        assert!(!model.offer_default);
        model.refresh(&prefs, &assets, None, active, &Flow::Done { offer: true });
        assert!(model.offer_default);

        assert!(!model.take_default_request());
        model.default_requested = true;
        assert!(model.take_default_request(), "the click is handed over");
        assert!(!model.take_default_request(), "once");
    }

    #[test]
    fn the_page_shows_which_renderer_draws() {
        let by = |renderer| ActiveRenderer(Some(renderer));
        assert_eq!(in_use(ActiveRenderer(None)), None);
        assert_eq!(in_use(by(Renderer::Vrm)), Some(DisplayMode::Vrm));
        // Auto and 2D may be drawn either way; the section says which.
        assert_eq!(in_use(by(Renderer::Puppet)), Some(DisplayMode::TwoD));
        assert_eq!(in_use(by(Renderer::Sprite)), Some(DisplayMode::TwoD));
        let headings = |active| -> Vec<String> {
            let panels = panels::all();
            panels.iter().map(|p| heading(p.as_ref(), active)).collect()
        };
        assert_eq!(
            headings(by(Renderer::Puppet)),
            ["3D", "2D puppet (in use)", "2D images"]
        );
        assert_eq!(
            headings(ActiveRenderer(None)),
            ["3D", "2D puppet", "2D images"]
        );
    }
}
