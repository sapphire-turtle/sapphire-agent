//! Draws an ayatsuri_2d puppet.

#[cfg(test)]
pub mod fixture;
mod gpu;
mod masks;
mod rig;

pub(crate) use gpu::PLAIN;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use ayatsuri_core::Puppet;
use ayatsuri_format::model::{Blend, ColorBlend, Model};
use bevy::prelude::*;
use bevy::render::renderer::RenderDevice;
use bevy::tasks::{AsyncComputeTaskPool, Task, block_on, poll_once};
use sapphire_agent_core::PuppetConfig;
use sapphire_agent_core::render::{Framing, Renderer, ViewSpec};
use tracing::warn;

use crate::app::{ActionLengths, Avatar, Canvas, Load, Tick, ViewState};
use crate::{framing, texture};
use gpu::{Mix, Part, Picture, Pictures, Run, Vertex};
use masks::MaskPlan;
use rig::Rig;

/// A view whose puppet is being read.
#[derive(Component)]
struct Reading(Task<Result<Ready, String>>);

struct Ready {
    config: PuppetConfig,
    rig: Rig,
    textures: Vec<Image>,
}

/// A view and its puppet.
#[derive(Component)]
struct Stage {
    config: PuppetConfig,
    rig: Rig,
    masks: MaskPlan,
    textures: Arc<Vec<Handle<Image>>>,
    stepped: Instant,
}

/// The models whose shortcomings the log has named.
#[derive(Resource, Default)]
struct Said(HashSet<String>);

pub(crate) struct PuppetRenderer;

impl Plugin for PuppetRenderer {
    fn build(&self, app: &mut App) {
        app.add_plugins(gpu::PuppetPass)
            .init_resource::<Said>()
            .add_systems(Update, (prepare, enter, act).chain().in_set(Tick::Draw));
    }
}

/// How a blend is drawn, and whether that is what it asks for.
fn mix(blend: Blend) -> (Mix, bool) {
    match blend.color {
        ColorBlend::AddCompatible => (Mix::Additive, true),
        ColorBlend::MultiplyCompatible => (Mix::Multiplicative, true),
        _ => (Mix::Normal, blend == Blend::NORMAL),
    }
}

/// What the model asks for and does not get, the first time it is asked.
fn remarks(said: &mut Said, name: &str, missing: &[&str], model: &Model) -> Vec<String> {
    if !said.0.insert(name.to_owned()) {
        return Vec::new();
    }
    let mut remarks: Vec<String> = missing
        .iter()
        .map(|id| format!("{name} has no parameter {id} to move"))
        .collect();
    let meshes = model.art_meshes.iter().map(|m| Blend::of(m.blend, m.flags));
    let unsupported: BTreeSet<String> = meshes
        .filter(|blend| !mix(*blend).1)
        .map(|blend| format!("{:?}/{:?}", blend.color, blend.alpha))
        .collect();
    if !unsupported.is_empty() {
        let blends = Vec::from_iter(unsupported).join(", ");
        remarks.push(format!("{name} uses blends drawn as normal ones: {blends}"));
    }
    if model.parts.iter().any(|part| part.offscreen.is_some()) {
        remarks.push(format!("{name} has offscreen parts, drawn mesh by mesh"));
    }
    remarks
}

fn prepare(
    mut commands: Commands,
    avatar: Res<Avatar>,
    views: Query<(Entity, &ViewState), Added<ViewState>>,
) {
    for (view, state) in &views {
        let config = avatar.config.as_ref().ok().and_then(|c| c.puppet.clone());
        if let (Some(Renderer::Puppet), Some(config)) = (state.renderer, config) {
            let dir = avatar.dir.clone();
            let read = AsyncComputeTaskPool::get().spawn(async move { read(dir, config) });
            commands.entity(view).insert(Reading(read));
        }
    }
}

fn read(dir: PathBuf, config: PuppetConfig) -> Result<Ready, String> {
    let named = |reason| format!("{}: {reason}", config.model);
    let bytes = std::fs::read(dir.join(&config.model)).map_err(|e| named(e.to_string()))?;
    let mut rig = rig::load(&bytes, &config).map_err(named)?;
    let textures = rig.take_textures().into_iter();
    Ok(Ready {
        textures: textures.map(texture::premultiplied).collect(),
        rig,
        config,
    })
}

fn enter(
    mut commands: Commands,
    mut images: ResMut<Assets<Image>>,
    mut said: ResMut<Said>,
    device: Res<RenderDevice>,
    mut views: Query<(Entity, &mut Reading, &mut Load, &mut ViewState)>,
) {
    for (view, mut reading, mut load, mut state) in &mut views {
        let Some(read) = block_on(poll_once(&mut reading.0)) else {
            continue;
        };
        commands.entity(view).remove::<Reading>();
        let Ready {
            config,
            rig,
            textures,
        } = match read {
            Ok(ready) => ready,
            Err(reason) => {
                *load = Load::Failed(reason);
                continue;
            }
        };
        let model = rig.puppet().model();
        let masks = masks::plan(model);
        let most = device.limits().max_texture_array_layers as usize;
        if masks.sets.len() > most {
            let sets = masks.sets.len();
            let reason = format!("{}: {sets} mask sets are over {most}", config.model);
            *load = Load::Failed(reason);
            continue;
        }
        for remark in remarks(&mut said, &config.model, rig.missing(), model) {
            warn!("{remark}");
        }
        let actions = config.actions.keys();
        let lengths: BTreeMap<_, _> = actions
            .filter_map(|name| Some((name.clone(), rig.action_length(name)?)))
            .collect();
        *load = Load::Loaded(rig.caps());
        let textures = textures.into_iter().map(|t| images.add(t)).collect();
        commands.entity(view).insert((
            ActionLengths(lengths),
            Stage {
                config,
                rig,
                masks,
                textures: Arc::new(textures),
                stepped: Instant::now(),
            },
        ));
        // Have it drawn.
        state.set_changed();
    }
}

/// Pose the puppets of the views drawn this tick.
fn act(
    mut pictures: ResMut<Pictures>,
    mut views: Query<(&mut Stage, &ViewState, &Canvas), Changed<ViewState>>,
) {
    pictures.0.clear();
    for (mut stage, state, canvas) in &mut views {
        let now = Instant::now();
        let passed = now.duration_since(stage.stepped).as_secs_f32();
        stage.stepped = now;
        stage.rig.step(&state.cues, passed);
        let picture = compose(&stage, &state.spec, canvas.image.clone());
        pictures.0.push(Arc::new(picture));
    }
}

/// From the puppet's units to the picture.
struct Projection2d {
    scale: Vec2,
    offset: Vec2,
}

impl Projection2d {
    fn new(model: &Model, face: Option<[u32; 4]>, spec: &ViewSpec) -> Self {
        let canvas = &model.canvas;
        let whole = Vec2::new(canvas.width, canvas.height);
        let pixels = whole.ceil().as_uvec2().max(UVec2::ONE);
        let rect = match spec.framing {
            Framing::Face => framing::face_crop(pixels, face).as_rect(),
            Framing::Full => Rect::from_corners(Vec2::ZERO, whole),
        };
        let view = Vec2::new(spec.width as f32, spec.height as f32);
        // All of the rect, as large as it fits.
        let zoom = (view / rect.size()).min_element();
        // The canvas's y points down, the picture's up.
        let scale = Vec2::new(2.0, -2.0) * zoom / view;
        let origin = Vec2::new(canvas.origin_x, canvas.origin_y);
        Self {
            scale: scale * canvas.pixels_per_unit,
            offset: (origin - rect.center()) * scale,
        }
    }

    fn apply(&self, at: &[f32]) -> [f32; 2] {
        (Vec2::new(at[0], at[1]) * self.scale + self.offset).to_array()
    }
}

fn compose(stage: &Stage, spec: &ViewSpec, image: Handle<Image>) -> Picture {
    let puppet = stage.rig.puppet();
    let model = puppet.model();
    let projection = Projection2d::new(model, stage.config.face, spec);
    let mut picture = Picture {
        image,
        background: spec.background,
        textures: stage.textures.clone(),
        vertices: Vec::new(),
        indices: Vec::new(),
        parts: Vec::new(),
        clips: Vec::new(),
        masks: Vec::new(),
        runs: Vec::new(),
    };
    for set in &stage.masks.sets {
        let mut runs = Vec::new();
        for mesh in set {
            if let Some(m) = puppet.mesh_geometry(*mesh as usize) {
                let indices = add(&mut picture, &projection, m.positions, m.uvs, m.indices);
                runs.push(Run {
                    texture: m.texture as usize,
                    mix: Mix::Normal,
                    indices,
                });
            }
        }
        picture.masks.push(runs);
    }
    for d in puppet.drawables() {
        let opacity = d.opacity * layer_opacity(puppet, d.mesh);
        if opacity <= 0.0 {
            continue;
        }
        let indices = add(&mut picture, &projection, d.positions, d.uvs, d.indices);
        let clips = &stage.masks.of_mesh[d.mesh];
        picture.parts.push(Part {
            multiply: d.color.multiply,
            opacity: opacity.min(1.0),
            screen: d.color.screen,
            first_clip: picture.clips.len() as u32,
            clip_count: clips.len() as u32,
            _pad: [0; 3],
        });
        let clips = clips.iter();
        picture
            .clips
            .extend(clips.map(|(set, outside)| *set as u32 * 2 + u32::from(*outside)));
        let (texture, mix) = (d.texture as usize, mix(d.blend).0);
        match picture.runs.last_mut() {
            Some(last) if last.texture == texture && last.mix == mix => {
                last.indices.end = indices.end;
            }
            _ => picture.runs.push(Run {
                texture,
                mix,
                indices,
            }),
        }
    }
    picture
}

/// How much the offscreen parts around a mesh let through.
fn layer_opacity(puppet: &Puppet, mesh: usize) -> f32 {
    let layers = puppet.layers_of(mesh).iter();
    layers
        .filter_map(|part| puppet.layer(*part as usize))
        .map(|layer| layer.opacity)
        .product()
}

/// Add a mesh's triangles, which belong to the next part.
fn add(
    picture: &mut Picture,
    projection: &Projection2d,
    positions: &[f32],
    uvs: &[f32],
    indices: &[u16],
) -> std::ops::Range<u32> {
    let first = picture.vertices.len() as u32;
    let part = picture.parts.len() as u32;
    let corners = positions.as_chunks::<2>().0.iter();
    let corners = corners.zip(uvs.as_chunks::<2>().0);
    picture.vertices.extend(corners.map(|(at, uv)| Vertex {
        at: projection.apply(at),
        uv: [uv[0], uv[1]],
        part,
    }));
    let start = picture.indices.len() as u32;
    let whole = indices.len() / 3 * 3;
    let indices = indices[..whole].iter();
    picture
        .indices
        .extend(indices.map(|i| first + u32::from(*i)));
    start..picture.indices.len() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use ayatsuri_format::model::{AlphaBlend, flags};

    #[test]
    fn an_unsupported_blend_is_drawn_as_normal_and_named_once() {
        let of = |color, alpha| mix(Blend { color, alpha });
        let over = AlphaBlend::Over;
        assert_eq!(of(ColorBlend::Normal, over), (Mix::Normal, true));
        assert_eq!(of(ColorBlend::AddCompatible, over), (Mix::Additive, true));
        assert_eq!(of(ColorBlend::Overlay, over), (Mix::Normal, false));
        assert_eq!(
            of(ColorBlend::Normal, AlphaBlend::Atop),
            (Mix::Normal, false)
        );

        let mut model = fixture::face().model;
        model.art_meshes[0].flags |= flags::BLEND_ADDITIVE;
        for mesh in [1, 2] {
            model.art_meshes[mesh].blend.color = ColorBlend::Overlay;
        }
        let mut said = Said::default();
        let missing = ["ParamAngleX"];
        let remarks_1 = remarks(&mut said, "a.aom", &missing, &model);
        assert_eq!(remarks_1.len(), 2, "{remarks_1:?}");
        assert!(remarks_1[0].contains("ParamAngleX"), "{remarks_1:?}");
        assert!(remarks_1[1].ends_with(": Overlay/Over"), "{remarks_1:?}");
        assert!(remarks(&mut said, "a.aom", &missing, &model).is_empty());
    }
}
