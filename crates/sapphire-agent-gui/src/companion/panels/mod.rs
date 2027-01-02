//! The Character page's sections for the avatar's own files, one for each
//! way to draw it.

pub(crate) mod header;
pub(crate) mod sprite;

use bevy::math::UVec2;
use bevy_egui::egui;
use sapphire_agent_core::AvatarConfig;
use sha2::{Digest as _, Sha256};

use super::FilePicker;
use crate::avatar::AvatarOps;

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
    fn title(&self) -> &str;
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
    vec![Box::new(sprite::SpritePanel::default())]
}

/// The first 8 hex digits of the sha256 of `bytes`. It goes in the names of
/// uploads, so that one never overwrites a file something else still uses.
fn short_hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
