//! The "2D puppet" section of the Character page: an ayatsuri_2d model, and
//! the names of the animations in it that it idles with and that each
//! action plays. The names are typed in: the GUI does not read the model.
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

const TITLE: &str = "2D puppet";
const MODEL: FileFilter = FileFilter {
    name: "ayatsuri_2d model",
    extensions: &["aom"],
};

/// Draws the avatar with the model at `path`, creating `[puppet]` as needed.
pub(super) fn with_model(config: &mut AvatarConfig, path: String) -> Result<(), String> {
    config.puppet.get_or_insert_default().model = path;
    Ok(())
}

/// Takes the puppet away, and with it all that was set up for it; the files
/// stay.
pub(super) fn without_model(config: &mut AvatarConfig) -> Result<(), String> {
    config.puppet.take().map(|_| ()).ok_or_else(no_model)
}

fn no_model() -> String {
    "there is no puppet".to_owned()
}

/// Sets what plays when nothing else does, or nothing.
pub(super) fn with_idle(config: &mut AvatarConfig, idle: Option<String>) -> Result<(), String> {
    config.puppet.as_mut().ok_or_else(no_model)?.idle = idle;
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
    let section = config.puppet.as_mut().ok_or_else(no_model)?;
    section.actions.insert(name.to_owned(), plays);
    Ok(())
}

pub(super) fn rename_action(config: &mut AvatarConfig, from: &str, to: &str) -> Result<(), String> {
    rename(
        &mut config.puppet.as_mut().ok_or_else(no_model)?.actions,
        from,
        to,
    )
}

/// Removes an action; its file stays.
pub(super) fn remove_action(config: &mut AvatarConfig, name: &str) -> Result<(), String> {
    remove(
        &mut config.puppet.as_mut().ok_or_else(no_model)?.actions,
        name,
    )
}

/// Where an upload of the model `bytes` is stored. The content hash keeps it
/// from overwriting a file something else still uses.
fn upload_path(bytes: &[u8]) -> String {
    format!("puppet/model-{}.aom", short_hash(bytes))
}

pub(crate) struct PuppetPanel {
    work: Work<()>,
    renaming: Option<(String, String)>,
    /// The idle animation as typed, until it is set.
    idle: Option<String>,
    new_action: String,
    new_plays: String,
}

impl Default for PuppetPanel {
    fn default() -> Self {
        Self {
            work: Work::new(TITLE),
            renaming: None,
            idle: None,
            new_action: String::new(),
            new_plays: String::new(),
        }
    }
}

impl RendererPanel for PuppetPanel {
    fn title(&self) -> &'static str {
        TITLE
    }

    fn renderer(&self) -> Renderer {
        Renderer::Puppet
    }

    fn ui(&mut self, ui: &mut egui::Ui, cx: &mut PanelContext<'_>) {
        if let Some(((), bytes)) = self.work.poll(cx) {
            let path = upload_path(&bytes);
            let stored = path.clone();
            self.work
                .upload(cx, path, bytes, move |c| with_model(c, stored.clone()));
        }
        let busy = self.work.busy();
        self.work.error_ui(ui);
        let puppet = cx.config.and_then(|c| c.puppet.as_ref());

        ui.horizontal(|ui| {
            ui.label("Model");
            ui.weak(puppet.map_or("none", |p| p.model.as_str()));
            if ui
                .add_enabled(!busy, egui::Button::new("Set model…").small())
                .clicked()
            {
                self.work.choose(cx, "2D puppet".to_owned(), MODEL, ());
            }
            if puppet.is_some()
                && ui
                    .add_enabled(!busy, egui::Button::new("Remove").small())
                    .on_hover_text("Stop drawing the character as a puppet; the file stays")
                    .clicked()
            {
                self.work.edit(cx, without_model);
            }
        });
        if let Some(puppet) = puppet {
            ui.horizontal(|ui| {
                ui.label("Idle animation");
                let set = puppet.idle.as_deref().unwrap_or_default();
                let mut typed = self.idle.clone().unwrap_or_else(|| set.to_owned());
                let field = ui.add(egui::TextEdit::singleline(&mut typed).desired_width(120.0));
                if field.changed() {
                    self.idle = Some(typed.clone());
                }
                let typed = typed.trim();
                if ui
                    .add_enabled(!busy && typed != set, egui::Button::new("Set").small())
                    .clicked()
                {
                    let idle = (!typed.is_empty()).then(|| typed.to_owned());
                    self.work.edit(cx, move |c| with_idle(c, idle.clone()));
                }
                // Set, here or on another device: nothing typed is pending.
                if !self.work.busy() && self.idle.as_deref().map(str::trim) == Some(set) {
                    self.idle = None;
                }
            });
            ui.separator();
            ui.label("Actions");
            for (name, plays) in &puppet.actions {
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
                ui.label("plays");
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_plays)
                        .desired_width(120.0)
                        .hint_text("animation"),
                );
                let name = self.new_action.trim().to_owned();
                let plays = self.new_plays.trim().to_owned();
                let problem = new_action_error(&puppet.actions, &name);
                let ready = !busy && problem.is_none() && !plays.is_empty();
                if ui.add_enabled(ready, egui::Button::new("Add")).clicked() {
                    self.work
                        .edit(cx, move |c| with_action(c, &name, plays.clone()));
                    self.new_action.clear();
                    self.new_plays.clear();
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
        assert_eq!(upload_path(b"a"), "puppet/model-ca978112.aom");
        assert_ne!(upload_path(b"a"), upload_path(b"b"));
    }
}
