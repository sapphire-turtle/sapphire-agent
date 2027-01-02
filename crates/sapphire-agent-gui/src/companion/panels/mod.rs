//! The Character page's sections for the avatar's own files, one for each
//! way to draw it.

pub(crate) mod header;
mod puppet;
mod sprite;
mod vrm;

use std::collections::BTreeMap;

use bevy::math::UVec2;
use bevy_egui::egui;
use sapphire_agent_core::AvatarConfig;
use sapphire_agent_core::render::Renderer;
use sha2::{Digest as _, Sha256};

use super::file_pick::{FileFilter, FilePicker, PickTicket};
use crate::avatar::{AvatarOps, OpTicket};

/// A section of the Character page: the settings for the files of one way
/// to draw the avatar.
///
/// Change the avatar only through [`AvatarOps::apply`]: it uploads first,
/// edits the agent's current config rather than the possibly stale
/// [`PanelContext::config`], and reports under the panel's `source` name.
/// The edit returns `Err(why)` when the change no longer fits that config
/// (another device renamed or removed what it edits), and nothing is set.
/// The page itself shows every source's op errors, so a panel need not
/// repeat them.
pub(crate) trait RendererPanel: Send {
    /// The section's heading.
    fn title(&self) -> &'static str;
    /// What draws the avatar this section sets up.
    fn renderer(&self) -> Renderer;
    fn ui(&mut self, ui: &mut egui::Ui, cx: &mut PanelContext<'_>);
}

/// What a [`RendererPanel`] sees and can do.
pub(crate) struct PanelContext<'a> {
    /// The avatar's config as the agent last had it, once fetched.
    pub config: Option<&'a AvatarConfig>,
    /// The image a sprite's others have to match in size, and that size.
    pub canvas: Option<&'a (String, UVec2)>,
    /// Uploads and config changes to the agent: use [`AvatarOps::apply`].
    pub ops: &'a AvatarOps,
    /// Asks the user for a file through the host's dialog.
    pub file_picker: &'a FilePicker,
}

/// The sections, in the order the page shows them.
pub(crate) fn all() -> Vec<Box<dyn RendererPanel>> {
    vec![
        Box::new(vrm::VrmPanel::default()),
        Box::new(puppet::PuppetPanel::default()),
        Box::new(sprite::SpritePanel::default()),
    ]
}

/// A change to the agent's config.
trait Edit: Fn(&mut AvatarConfig) -> Result<(), String> + Send + 'static {}
impl<F: Fn(&mut AvatarConfig) -> Result<(), String> + Send + 'static> Edit for F {}

/// The one thing a panel does at a time: picking the file for a `T`, or
/// changing the agent's avatar.
struct Work<T> {
    /// The panel's title, which its ops report their errors under.
    source: &'static str,
    pick: Option<(PickTicket, T)>,
    op: Option<OpTicket>,
    /// What the panel refused itself; the page shows the ops' errors.
    error: Option<String>,
}

impl<T> Work<T> {
    fn new(source: &'static str) -> Self {
        Self {
            source,
            pick: None,
            op: None,
            error: None,
        }
    }

    /// Whether a file pick or an op is under way, so edits wait.
    fn busy(&self) -> bool {
        self.pick.is_some() || self.op.is_some()
    }

    /// Every frame: notices a finished op, and returns the file picked, once.
    fn poll(&mut self, cx: &PanelContext<'_>) -> Option<(T, Vec<u8>)> {
        self.op.take_if(|op| cx.ops.result(op).is_some());
        let outcome = cx.file_picker.result(&self.pick.as_ref()?.0)?;
        let (_, target) = self.pick.take()?;
        match outcome {
            Ok(file) => file.map(|file| (target, file.bytes)),
            Err(e) => {
                self.error = Some(e);
                None
            }
        }
    }

    fn choose(&mut self, cx: &PanelContext<'_>, title: String, filter: FileFilter, target: T) {
        self.error = None;
        self.pick = Some((cx.file_picker.pick(title, vec![filter]), target));
    }

    /// Stores `bytes` at `path` and then runs `edit`. Refused on the agent's
    /// newer config, it is the op's error, which the page shows.
    fn upload(&mut self, cx: &PanelContext<'_>, path: String, bytes: Vec<u8>, edit: impl Edit) {
        self.op = Some(cx.ops.apply(self.source, vec![(path, bytes)], edit));
    }

    /// Runs a config-only edit after trying it on a copy, so a refusal shows
    /// here instead of being lost on the agent's side.
    fn edit(&mut self, cx: &PanelContext<'_>, edit: impl Edit) {
        self.error = None;
        if let Some(config) = cx.config
            && let Err(e) = edit(&mut config.clone())
        {
            self.error = Some(e);
            return;
        }
        self.op = Some(cx.ops.apply(self.source, Vec::new(), edit));
    }

    fn error_ui(&self, ui: &mut egui::Ui) {
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }

    fn progress_ui(&self, ui: &mut egui::Ui) {
        if self.pick.is_some() {
            ui.weak("Waiting for the file dialog…");
        } else if self.op.is_some() {
            ui.weak("Saving…");
        }
    }
}

/// Why `name` cannot name `what` ("a pose", "an action"): it becomes a
/// component of the upload path, which the agent checks (`validate_path`).
fn name_error(what: &str, name: &str) -> Option<String> {
    if name.is_empty() {
        Some(format!("{what} needs a name"))
    } else if name.contains(['/', '\\', ':']) {
        Some(format!("{what} name cannot contain / \\ or :"))
    } else if name.starts_with('.') || name.ends_with(".uploading") {
        // The agent refuses hidden and in-flight names (`is_transient`),
        // and `.`/`..` start with a dot.
        Some(format!(
            "{what} name cannot start with . or end in .uploading"
        ))
    } else {
        None
    }
}

/// Why `name` cannot be a new action among `actions`.
fn new_action_error(actions: &BTreeMap<String, String>, name: &str) -> Option<String> {
    name_error("an action", name).or_else(|| {
        actions
            .contains_key(name)
            .then(|| format!("there is already an action named {name}"))
    })
}

fn rename(actions: &mut BTreeMap<String, String>, from: &str, to: &str) -> Result<(), String> {
    if from == to {
        return Ok(());
    }
    if let Some(why) = new_action_error(actions, to) {
        return Err(why);
    }
    let plays = actions.remove(from).ok_or_else(|| no_action(from))?;
    actions.insert(to.to_owned(), plays);
    Ok(())
}

fn remove(actions: &mut BTreeMap<String, String>, name: &str) -> Result<(), String> {
    actions
        .remove(name)
        .map(|_| ())
        .ok_or_else(|| no_action(name))
}

fn no_action(name: &str) -> String {
    format!("there is no action named {name}")
}

/// What was clicked in a row of [`action_row`].
enum ActionClick {
    Rename { from: String, to: String },
    Remove(String),
}

/// One action: its name, what it plays, and the buttons to rename and
/// remove it. `renaming` is the action being renamed and the name typed so
/// far.
fn action_row(
    ui: &mut egui::Ui,
    busy: bool,
    renaming: &mut Option<(String, String)>,
    name: &str,
    plays: &str,
) -> Option<ActionClick> {
    let mut clicked = None;
    ui.horizontal(|ui| match renaming {
        Some((from, to)) if from == name => {
            let field = ui.add(egui::TextEdit::singleline(to).desired_width(120.0));
            let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let button = ui.add_enabled(!busy, egui::Button::new("Rename"));
            if !busy && (button.clicked() || entered) {
                clicked = Some(ActionClick::Rename {
                    from: from.clone(),
                    to: to.trim().to_owned(),
                });
                *renaming = None;
            } else if ui.button("Cancel").clicked() {
                *renaming = None;
            }
        }
        _ => {
            ui.strong(name);
            ui.weak(plays);
            if ui
                .add_enabled(!busy, egui::Button::new("Rename").small())
                .clicked()
            {
                *renaming = Some((name.to_owned(), name.to_owned()));
            }
            if ui
                .add_enabled(!busy, egui::Button::new("Remove").small())
                .clicked()
            {
                clicked = Some(ActionClick::Remove(name.to_owned()));
            }
        }
    });
    clicked
}

/// The first 8 hex digits of the sha256 of `bytes`. It goes in the names of
/// uploads, so that one never overwrites a file something else still uses.
fn short_hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use sapphire_agent_core::{PuppetConfig, SpriteConfig, VrmConfig};

    use super::*;

    /// A config with every section, so that an edit of one can be seen to
    /// leave the others alone.
    fn full() -> AvatarConfig {
        AvatarConfig {
            vrm: Some(VrmConfig {
                model: "m.vrm".into(),
                ..Default::default()
            }),
            puppet: Some(PuppetConfig {
                model: "m.aom".into(),
                face: Some([1, 2, 3, 4]),
                ..Default::default()
            }),
            sprite: Some(SpriteConfig {
                default_pose: "normal".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The same rules for the sections that have a model, an idle animation
    /// and actions.
    macro_rules! section_tests {
        ($section:ident) => {
            mod $section {
                use super::super::$section::*;
                use super::*;

                #[test]
                fn a_model_creates_the_section() {
                    let mut config = AvatarConfig::default();
                    with_model(&mut config, "a".into()).unwrap();
                    assert_eq!(config.$section.as_ref().unwrap().model, "a");
                    // Another model keeps what was set up for it.
                    with_action(&mut config, "wave", "w".into()).unwrap();
                    with_model(&mut config, "b".into()).unwrap();
                    let section = config.$section.unwrap();
                    assert_eq!((section.model.as_str(), section.actions.len()), ("b", 1));
                }

                #[test]
                fn removing_the_model_removes_the_section() {
                    let mut config = full();
                    without_model(&mut config).unwrap();
                    assert!(config.$section.is_none());
                    assert!(without_model(&mut config).is_err(), "already gone");
                }

                #[test]
                fn idle_can_be_set_and_cleared() {
                    let mut config = full();
                    with_idle(&mut config, Some("i".into())).unwrap();
                    assert_eq!(config.$section.as_ref().unwrap().idle.as_deref(), Some("i"));
                    with_idle(&mut config, None).unwrap();
                    assert_eq!(config.$section.as_ref().unwrap().idle, None);
                    let mut empty = AvatarConfig::default();
                    assert!(with_idle(&mut empty, Some("i".into())).is_err());
                    assert!(empty.$section.is_none());
                }

                #[test]
                fn actions_are_added_renamed_and_removed() {
                    let mut config = full();
                    with_action(&mut config, "wave", "w".into()).unwrap();
                    // Again: it plays something else.
                    with_action(&mut config, "wave", "x".into()).unwrap();
                    rename_action(&mut config, "wave", "greet").unwrap();
                    rename_action(&mut config, "greet", "greet").unwrap();
                    let actions = &config.$section.as_ref().unwrap().actions;
                    assert_eq!(actions.len(), 1);
                    assert_eq!(actions["greet"], "x");
                    remove_action(&mut config, "greet").unwrap();
                    assert!(config.$section.as_ref().unwrap().actions.is_empty());
                    assert!(remove_action(&mut config, "greet").is_err());
                    assert!(rename_action(&mut config, "greet", "wave").is_err());
                }

                #[test]
                fn a_taken_or_empty_action_name_is_refused() {
                    let mut config = full();
                    with_action(&mut config, "wave", "w".into()).unwrap();
                    with_action(&mut config, "nod", "n".into()).unwrap();
                    let before = config.clone();
                    for bad in ["nod", "", "a/b", ".hidden"] {
                        assert!(rename_action(&mut config, "wave", bad).is_err(), "{bad}");
                    }
                    assert!(with_action(&mut config, "", "w".into()).is_err());
                    assert_eq!(config, before);
                }

                #[test]
                fn the_other_sections_are_left_alone() {
                    let mut config = full();
                    with_model(&mut config, "b".into()).unwrap();
                    with_idle(&mut config, Some("i".into())).unwrap();
                    with_action(&mut config, "wave", "w".into()).unwrap();
                    without_model(&mut config).unwrap();
                    let mut expected = full();
                    expected.$section = None;
                    assert_eq!(config, expected);
                }
            }
        };
    }
    section_tests!(vrm);
    section_tests!(puppet);

    #[test]
    fn each_kind_of_avatar_has_a_section() {
        let titles: Vec<_> = all().iter().map(|p| (p.title(), p.renderer())).collect();
        assert_eq!(
            titles,
            [
                ("3D", Renderer::Vrm),
                ("2D puppet", Renderer::Puppet),
                ("2D images", Renderer::Sprite)
            ]
        );
    }
}
