//! The "3D" section of the Character page: a VRM model, the animation it
//! idles with and the one each action plays.
//!
//! The edits are pure functions over [`AvatarConfig`] so they test without
//! egui; the panel only wires them to buttons and to the file picker.

use bevy_egui::egui;
use sapphire_agent_core::AvatarConfig;
use sapphire_agent_core::render::Renderer;

use super::{
    ActionClick, PanelContext, RendererPanel, Work, action_row, name_error, new_action_error,
    remove, rename, short_hash,
};
use crate::companion::file_pick::FileFilter;

const TITLE: &str = "3D";
const MODEL: FileFilter = FileFilter {
    name: "VRM model",
    extensions: &["vrm"],
};
const ANIMATION: FileFilter = FileFilter {
    name: "VRM animation",
    extensions: &["vrma"],
};

/// Draws the avatar with the model at `path`, creating `[vrm]` as needed.
pub(super) fn with_model(config: &mut AvatarConfig, path: String) -> Result<(), String> {
    config.vrm.get_or_insert_default().model = path;
    Ok(())
}

/// Takes the 3D model away, and with it all that was set up for it; the files
/// stay.
pub(super) fn without_model(config: &mut AvatarConfig) -> Result<(), String> {
    config.vrm.take().map(|_| ()).ok_or_else(no_model)
}

fn no_model() -> String {
    "there is no 3D model".to_owned()
}

/// Sets what plays when nothing else does, or nothing.
pub(super) fn with_idle(config: &mut AvatarConfig, idle: Option<String>) -> Result<(), String> {
    config.vrm.as_mut().ok_or_else(no_model)?.idle = idle;
    Ok(())
}

/// Has the action `name` play `plays`, adding it if it is not there.
pub(super) fn with_action(
    config: &mut AvatarConfig,
    name: &str,
    plays: String,
) -> Result<(), String> {
    if let Some(why) = name_error("an action", name) {
        return Err(why);
    }
    let section = config.vrm.as_mut().ok_or_else(no_model)?;
    section.actions.insert(name.to_owned(), plays);
    Ok(())
}

pub(super) fn rename_action(config: &mut AvatarConfig, from: &str, to: &str) -> Result<(), String> {
    rename(
        &mut config.vrm.as_mut().ok_or_else(no_model)?.actions,
        from,
        to,
    )
}

/// Removes an action; its file stays.
pub(super) fn remove_action(config: &mut AvatarConfig, name: &str) -> Result<(), String> {
    remove(&mut config.vrm.as_mut().ok_or_else(no_model)?.actions, name)
}

/// What a file is picked for.
#[derive(Clone, Debug, PartialEq)]
enum Slot {
    Model,
    Idle,
    Action(String),
}

/// Where an upload of `bytes` for `slot` is stored. The content hash keeps
/// it from overwriting a file something else still uses.
fn upload_path(slot: &Slot, bytes: &[u8]) -> String {
    let hash = short_hash(bytes);
    match slot {
        Slot::Model => format!("vrm/model-{hash}.vrm"),
        Slot::Idle => format!("vrm/idle-{hash}.vrma"),
        Slot::Action(name) => format!("vrm/actions/{name}-{hash}.vrma"),
    }
}

/// Both kinds of file are glTF binaries.
fn check_file(bytes: &[u8]) -> Result<(), String> {
    if bytes.starts_with(b"glTF") {
        Ok(())
    } else {
        Err("the file is not a VRM model or animation".to_owned())
    }
}

pub(crate) struct VrmPanel {
    work: Work<Slot>,
    renaming: Option<(String, String)>,
    new_action: String,
}

impl Default for VrmPanel {
    fn default() -> Self {
        Self {
            work: Work::new(TITLE),
            renaming: None,
            new_action: String::new(),
        }
    }
}

impl VrmPanel {
    fn store(&mut self, cx: &PanelContext<'_>, slot: Slot, bytes: Vec<u8>) {
        if let Err(e) = check_file(&bytes) {
            self.work.error = Some(e);
            return;
        }
        let path = upload_path(&slot, &bytes);
        let stored = path.clone();
        self.work
            .upload(cx, path, bytes, move |config| match &slot {
                Slot::Model => with_model(config, stored.clone()),
                Slot::Idle => with_idle(config, Some(stored.clone())),
                Slot::Action(name) => with_action(config, name, stored.clone()),
            });
    }
}

impl RendererPanel for VrmPanel {
    fn title(&self) -> &'static str {
        TITLE
    }

    fn renderer(&self) -> Renderer {
        Renderer::Vrm
    }

    fn ui(&mut self, ui: &mut egui::Ui, cx: &mut PanelContext<'_>) {
        if let Some((slot, bytes)) = self.work.poll(cx) {
            self.store(cx, slot, bytes);
        }
        let busy = self.work.busy();
        self.work.error_ui(ui);
        let vrm = cx.config.and_then(|c| c.vrm.as_ref());

        ui.horizontal(|ui| {
            ui.label("Model");
            ui.weak(vrm.map_or("none", |v| v.model.as_str()));
            if ui
                .add_enabled(!busy, egui::Button::new("Set model…").small())
                .clicked()
            {
                let title = "3D model".to_owned();
                self.work.choose(cx, title, MODEL, Slot::Model);
            }
            if vrm.is_some()
                && ui
                    .add_enabled(!busy, egui::Button::new("Remove").small())
                    .on_hover_text("Stop drawing the character in 3D; the files stay")
                    .clicked()
            {
                self.work.edit(cx, without_model);
            }
        });
        if let Some(vrm) = vrm {
            ui.horizontal(|ui| {
                ui.label("Idle animation");
                ui.weak(vrm.idle.as_deref().unwrap_or("none"));
                if ui
                    .add_enabled(!busy, egui::Button::new("Set animation…").small())
                    .clicked()
                {
                    let title = "Idle animation".to_owned();
                    self.work.choose(cx, title, ANIMATION, Slot::Idle);
                }
                if vrm.idle.is_some()
                    && ui
                        .add_enabled(!busy, egui::Button::new("Clear").small())
                        .clicked()
                {
                    self.work.edit(cx, |c| with_idle(c, None));
                }
            });
            ui.separator();
            ui.label("Actions");
            for (name, plays) in &vrm.actions {
                match action_row(ui, busy, &mut self.renaming, name, plays) {
                    Some(ActionClick::Rename { from, to }) => {
                        self.work.edit(cx, move |c| rename_action(c, &from, &to));
                    }
                    Some(ActionClick::Remove(name)) => {
                        self.work.edit(cx, move |c| remove_action(c, &name));
                    }
                    None => {}
                }
            }
            ui.horizontal(|ui| {
                ui.label("New action");
                ui.add(egui::TextEdit::singleline(&mut self.new_action).desired_width(120.0));
                let name = self.new_action.trim().to_owned();
                let problem = new_action_error(&vrm.actions, &name);
                let add =
                    ui.add_enabled(!busy && problem.is_none(), egui::Button::new("Animation…"));
                if add.clicked() {
                    let title = format!("Animation for {name}");
                    self.work.choose(cx, title, ANIMATION, Slot::Action(name));
                    self.new_action.clear();
                } else if !name.is_empty()
                    && let Some(problem) = problem
                {
                    ui.weak(problem);
                }
            });
        }
        self.work.progress_ui(ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uploads_do_not_overwrite_each_other() {
        let wave = Slot::Action("wave".into());
        let paths = [
            upload_path(&Slot::Model, b"a"),
            upload_path(&Slot::Model, b"b"),
            upload_path(&Slot::Idle, b"a"),
            upload_path(&wave, b"a"),
            upload_path(&wave, b"b"),
            upload_path(&Slot::Action("nod".into()), b"a"),
        ];
        let distinct: std::collections::BTreeSet<_> = paths.iter().collect();
        assert_eq!(distinct.len(), paths.len());
        assert_eq!(paths[0], "vrm/model-ca978112.vrm");
        assert_eq!(paths[3], "vrm/actions/wave-ca978112.vrma");
    }

    #[test]
    fn a_file_that_is_no_gltf_binary_is_refused_before_upload() {
        assert!(check_file(b"glTF\x02\0\0\0").is_ok());
        assert!(check_file(b"{\"asset\":{}}").is_err());
    }
}
