//! Draws a set of still pictures: a pose, and an expression laid over it.

mod resolve;

use std::collections::BTreeMap;
use std::path::PathBuf;

use bevy::camera::visibility::RenderLayers;
use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, Task, block_on, poll_once};
use sapphire_agent_core::render::{Framing, Renderer};
use sapphire_agent_core::{AvatarCaps, SpriteConfig};
use tracing::warn;

use crate::app::{Avatar, Load, PropOf, Tick, ViewState};
use crate::{framing, texture};

/// A view whose pictures are being read.
#[derive(Component)]
struct Reading(Task<Result<Pictures, String>>);

/// The pictures that fit together, by their paths in the config.
struct Pictures {
    config: SpriteConfig,
    canvas: UVec2,
    images: BTreeMap<String, Image>,
    caps: AvatarCaps,
}

/// A view and the sprite of each of its pictures.
#[derive(Component)]
struct Stage {
    config: SpriteConfig,
    canvas: UVec2,
    sprites: BTreeMap<String, Entity>,
}

pub(crate) struct SpriteRenderer;

impl Plugin for SpriteRenderer {
    fn build(&self, app: &mut App) {
        app.add_systems(Update, (prepare, enter, act).chain().in_set(Tick::Draw));
    }
}

fn prepare(
    mut commands: Commands,
    avatar: Res<Avatar>,
    views: Query<(Entity, &ViewState), Added<ViewState>>,
) {
    for (view, state) in &views {
        let config = avatar.config.as_ref().ok().and_then(|c| c.sprite.clone());
        if let (Some(Renderer::Sprite), Some(config)) = (state.renderer, config) {
            let dir = avatar.dir.clone();
            let read = AsyncComputeTaskPool::get().spawn(async move { read(dir, config) });
            commands.entity(view).insert(Reading(read));
        }
    }
}

/// Read every picture, leaving out what does not fit the default pose.
fn read(dir: PathBuf, config: SpriteConfig) -> Result<Pictures, String> {
    let one = |path: &str| {
        let bytes = std::fs::read(dir.join(path)).map_err(|e| e.to_string())?;
        texture::read(&bytes)
    };
    let default = config
        .poses
        .get(&config.default_pose)
        .ok_or_else(|| format!("there is no pose {:?}", config.default_pose))?;
    let base = one(&default.base).map_err(|e| format!("{}: {e}", default.base))?;
    let canvas = UVec2::from(base.dimensions());
    let mut images = BTreeMap::from([(default.base.clone(), texture::mipmapped(base))]);
    for pose in config.poses.values() {
        for path in std::iter::once(&pose.base).chain(pose.expressions.values()) {
            if images.contains_key(path) {
                continue;
            }
            let picture = one(path).and_then(|picture| {
                let size = UVec2::from(picture.dimensions());
                resolve::same_canvas(&[(default.base.clone(), canvas), (path.clone(), size)])?;
                Ok(texture::mipmapped(picture))
            });
            match picture {
                Ok(picture) => {
                    images.insert(path.clone(), picture);
                }
                Err(reason) => warn!("{path} is left out: {reason}"),
            }
        }
    }
    let caps = resolve::declared(&config, &|path| images.contains_key(path))
        .ok_or("the default pose has no picture")?;
    Ok(Pictures {
        config,
        canvas,
        images,
        caps,
    })
}

/// Lay the pictures out, all hidden, once they are read.
fn enter(
    mut commands: Commands,
    mut images: ResMut<Assets<Image>>,
    mut views: Query<(
        Entity,
        &mut Reading,
        &RenderLayers,
        &mut Load,
        &mut ViewState,
    )>,
) {
    for (view, mut reading, layers, mut load, mut state) in &mut views {
        let Some(read) = block_on(poll_once(&mut reading.0)) else {
            continue;
        };
        commands.entity(view).remove::<Reading>();
        let pictures = match read {
            Ok(pictures) => pictures,
            Err(reason) => {
                *load = Load::Failed(reason);
                continue;
            }
        };
        let mut sprites = BTreeMap::new();
        for (path, image) in pictures.images {
            let sprite = Sprite::from_image(images.add(image));
            let hidden = Visibility::Hidden;
            let sprite = commands.spawn((sprite, hidden, layers.clone(), PropOf(view)));
            sprites.insert(path, sprite.id());
        }
        commands.entity(view).insert(Stage {
            config: pictures.config,
            canvas: pictures.canvas,
            sprites,
        });
        *load = Load::Loaded(pictures.caps);
        // Have it drawn.
        state.set_changed();
    }
}

/// Show each view's pose, and its expressions as far as they are in.
fn act(
    mut views: Query<(&Stage, &ViewState, &mut Transform, &mut Projection), Changed<ViewState>>,
    mut sprites: Query<(&mut Sprite, &mut Visibility, &mut Transform), Without<Stage>>,
) {
    for (stage, state, mut camera, mut projection) in &mut views {
        let rect = match state.spec.framing {
            Framing::Face => framing::face_crop(stage.canvas, stage.config.face),
            Framing::Full => URect::from_corners(UVec2::ZERO, stage.canvas),
        };
        let (at, flat) = framing::flat(stage.canvas, rect);
        *camera = at;
        *projection = Projection::Orthographic(flat);

        let there = |path: &str| stage.sprites.contains_key(path);
        let pose = state.cues.pose.as_deref();
        let shown = |emotion| resolve::shown(&stage.config, &there, pose, emotion);
        // How opaque each picture is, and how far in front.
        let mut layers: BTreeMap<&str, (f32, f32)> = BTreeMap::new();
        for (emotion, share) in &state.cues.shares {
            if let Some(overlay) = shown(emotion).and_then(|s| s.overlay) {
                let front = layers.len() as f32 + 1.0;
                layers.entry(overlay).or_insert((0.0, front)).0 += share;
            }
        }
        if let Some(shown) = shown("neutral") {
            layers.insert(shown.base, (1.0, 0.0));
        }
        for (path, entity) in &stage.sprites {
            let Ok((mut sprite, mut visibility, mut place)) = sprites.get_mut(*entity) else {
                continue;
            };
            match layers.get(path.as_str()) {
                Some((alpha, front)) => {
                    sprite.color = Color::srgba(1.0, 1.0, 1.0, alpha.min(1.0));
                    place.translation.z = *front;
                    *visibility = Visibility::Inherited;
                }
                None => *visibility = Visibility::Hidden,
            }
        }
    }
}
