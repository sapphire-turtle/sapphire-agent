//! Draws a VRM model.
//!
//! A view's model waits in [`Preparing`] until its files are read, because
//! bevy_vrm1 readies the animations of a model together and one broken clip
//! would hold up the rest. Then it is on a [`Stage`]: spawned, its clips
//! fitted to it, and settled in its idle pose before it is shown.

use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

use bevy::animation::RepeatAnimation;
use bevy::asset::{LoadState, RecursiveDependencyLoadState};
use bevy::camera::primitives::Aabb;
use bevy::camera::visibility::{NoCpuCulling, RenderLayers};
use bevy::ecs::system::SystemParam;
use bevy::gltf::Gltf;
use bevy::mesh::VertexAttributeValues;
use bevy::mesh::morph::MeshMorphWeights;
use bevy::mesh::skinning::{SkinnedMesh, SkinnedMeshInverseBindposes};
use bevy::prelude::*;
use bevy_vrm1::prelude::*;
use sapphire_agent_core::render::{Framing, Renderer};
use sapphire_agent_core::{AvatarCaps, SPRITE_EXPRESSIONS, VrmConfig};
use tracing::warn;

use crate::app::{ActionLengths, Avatar, Load, PropOf, Tick, ViewState};
use crate::{assets, framing, glb};

/// The camera's vertical field of view, in radians.
const FOV: f32 = 0.65;
/// How long one animation takes to become another.
const TRANSITION: Duration = Duration::from_millis(200);
/// How many ticks the idle pose settles before the model is shown.
const SETTLE: u32 = 4;
/// A model not ready by now never will be.
const TIMEOUT: Duration = Duration::from_secs(60);
/// How far to the side and up the eyes look at most, as a slope.
const LOOK: Vec2 = Vec2::new(0.6, 0.4);
/// More layers than views: the one light shines on all of them.
const LIT_LAYERS: usize = 256;

/// What the agent may ask of a model with these preset expressions.
pub fn declared(presets: &[String], actions: &[String]) -> AvatarCaps {
    let has = |name: &&str| presets.iter().any(|p| p == name);
    let mut actions = actions.to_vec();
    actions.sort();
    AvatarCaps {
        expressions: std::iter::once("neutral")
            .chain(SPRITE_EXPRESSIONS.into_iter().filter(has))
            .map(str::to_owned)
            .collect(),
        actions,
        poses: Vec::new(),
    }
}

/// The models whose missing movements the log has named.
#[derive(Resource, Default)]
struct Said(HashSet<String>);

impl Said {
    /// The movements `model` cannot make, the first time it is asked.
    fn missing(&mut self, model: &str, presets: &[String]) -> Vec<&'static str> {
        if !self.0.insert(model.to_owned()) {
            return Vec::new();
        }
        ["blink", "aa"]
            .into_iter()
            .filter(|name| !presets.iter().any(|p| p == name))
            .collect()
    }
}

/// The gaze as expressions, for a model whose eyes are not bones.
fn look_weights(gaze: Vec2) -> [(&'static str, f32); 4] {
    [
        ("lookLeft", gaze.x.max(0.0)),
        ("lookRight", (-gaze.x).max(0.0)),
        ("lookUp", gaze.y.max(0.0)),
        ("lookDown", (-gaze.y).max(0.0)),
    ]
}

/// What the model's file says it can do.
#[derive(Clone)]
struct Abilities {
    presets: Vec<String>,
    /// Whether the eyes move by expressions instead of bones.
    looks_by_expression: bool,
    /// How far above the head bone the eyes are.
    eyes: f32,
}

/// A view whose files are being read.
#[derive(Component)]
struct Preparing {
    abilities: Abilities,
    model: Handle<Gltf>,
    standing: Handle<VrmaAsset>,
    idle: Option<Handle<VrmaAsset>>,
    actions: BTreeMap<String, Handle<VrmaAsset>>,
    since: Instant,
}

/// A view whose model stands before it.
#[derive(Component)]
struct Stage {
    abilities: Abilities,
    model: Entity,
    /// What the eyes look at.
    target: Entity,
    idle: Entity,
    actions: BTreeMap<String, Entity>,
    since: Instant,
    /// Ticks since the idle pose began, once it did.
    settled: Option<u32>,
    /// Where the head is at rest and how tall the model is, once settled.
    body: Option<Body>,
    /// When the action being played gives way to the idle pose again.
    acting_until: Option<Instant>,
}

struct Body {
    head: Vec3,
    height: f32,
    /// What the head bone carries: the head, its hair and ornaments.
    carried: Vec<Vec3>,
}

impl Body {
    fn new(head: Vec3, top: f32, carried: Vec<Vec3>) -> Result<Self, String> {
        // The cameras are placed by it, from the ground up.
        if !head.is_finite() || head.y <= 0.0 {
            return Err(format!(
                "the model's head is at a height of {}, not above the ground",
                head.y
            ));
        }
        Ok(Self {
            head,
            // A stray mesh must not send the camera away.
            height: top.clamp(head.y * 1.1, head.y * 1.8),
            carried,
        })
    }
}

/// Finds what moves with a bone.
#[derive(SystemParam)]
struct Carried<'w, 's> {
    children: Query<'w, 's, &'static Children>,
    places: Query<'w, 's, &'static GlobalTransform>,
    meshes: Query<'w, 's, (&'static Mesh3d, Option<&'static SkinnedMesh>)>,
    shapes: Res<'w, Assets<Mesh>>,
    bindposes: Res<'w, Assets<SkinnedMeshInverseBindposes>>,
}

impl Carried<'_, '_> {
    /// The vertices of `model` that `bone` and the bones on it carry, as seen
    /// from the bone. Going by the weights, it does not matter how the model
    /// is cut into meshes.
    fn by(&self, bone: Entity, model: Entity) -> Vec<Vec3> {
        let mut found = Vec::new();
        let Ok(place) = self.places.get(bone) else {
            return found;
        };
        let to_bone = place.affine().inverse();
        let on_bone: HashSet<Entity> = std::iter::once(bone)
            .chain(self.children.iter_descendants(bone))
            .collect();
        for part in self.children.iter_descendants(model) {
            let Ok((mesh, skin)) = self.meshes.get(part) else {
                continue;
            };
            let Some(shape) = self.shapes.get(&mesh.0) else {
                continue;
            };
            let Ok(VertexAttributeValues::Float32x3(points)) =
                shape.try_attribute(Mesh::ATTRIBUTE_POSITION)
            else {
                continue;
            };
            let Some(skin) = skin else {
                if let Ok(place) = self.places.get(part)
                    && on_bone.contains(&part)
                {
                    let at = to_bone * place.affine();
                    found.extend(points.iter().map(|p| at.transform_point3((*p).into())));
                }
                continue;
            };
            let (
                Some(bindposes),
                Ok(VertexAttributeValues::Uint16x4(joints)),
                Ok(VertexAttributeValues::Float32x4(weights)),
            ) = (
                self.bindposes.get(&skin.inverse_bindposes),
                shape.try_attribute(Mesh::ATTRIBUTE_JOINT_INDEX),
                shape.try_attribute(Mesh::ATTRIBUTE_JOINT_WEIGHT),
            )
            else {
                continue;
            };
            // Where each joint on the bone takes its vertices.
            let takes: Vec<Option<Mat4>> = skin
                .joints
                .iter()
                .zip(bindposes.iter())
                .map(|(joint, bindpose)| {
                    let place = self.places.get(*joint).ok()?;
                    let at = Mat4::from(to_bone * place.affine()) * *bindpose;
                    on_bone.contains(joint).then_some(at)
                })
                .collect();
            for ((point, joints), weights) in points.iter().zip(joints).zip(weights) {
                let (mut at, mut held) = (Vec3::ZERO, 0.0);
                for (joint, weight) in joints.iter().zip(weights) {
                    if let Some(Some(take)) = takes.get(usize::from(*joint)) {
                        at += take.transform_point3((*point).into()) * *weight;
                        held += weight;
                    }
                }
                // Not the neck, which the head only pulls at.
                if held > 0.5 {
                    found.push(at / held);
                }
            }
        }
        found
    }
}

/// On a clip that is fitted to its model.
#[derive(Component)]
struct Fitted;

/// On a model, whose meshes show in these layers only.
#[derive(Component)]
struct OnLayers(RenderLayers);

pub(crate) struct VrmRenderer;

impl Plugin for VrmRenderer {
    fn build(&self, app: &mut App) {
        app.add_plugins((VrmPlugin, VrmaPlugin))
            .init_resource::<Said>()
            .add_systems(Startup, light)
            .add_systems(
                Update,
                (prepare, enter, settle, place, keep_morphs, act)
                    .chain()
                    .in_set(Tick::Draw),
            )
            .add_observer(|clip: On<LoadedVrma>, mut commands: Commands| {
                commands.entity(clip.vrma).insert(Fitted);
            });
    }
}

fn light(mut commands: Commands) {
    commands.spawn((
        DirectionalLight {
            illuminance: 3000.0,
            ..default()
        },
        Transform::from_xyz(0.5, 2.0, 3.0).looking_at(Vec3::Y, Vec3::Y),
        (0..LIT_LAYERS).fold(RenderLayers::none(), |layers, layer| layers.with(layer)),
    ));
}

/// Read the files of the views that are to show a model.
fn prepare(
    mut commands: Commands,
    avatar: Res<Avatar>,
    server: Res<AssetServer>,
    mut said: ResMut<Said>,
    mut views: Query<(Entity, &ViewState, &mut Load), Added<ViewState>>,
) {
    for (view, state, mut load) in &mut views {
        if state.renderer != Some(Renderer::Vrm) {
            continue;
        }
        let Some(config) = avatar.config.as_ref().ok().and_then(|c| c.vrm.as_ref()) else {
            continue;
        };
        match read(config, &avatar, &server) {
            Ok(preparing) => {
                for name in said.missing(&config.model, &preparing.abilities.presets) {
                    warn!("{} has no {name:?} expression to move", config.model);
                }
                commands.entity(view).insert(preparing);
            }
            Err(reason) => *load = Load::Failed(format!("{}: {reason}", config.model)),
        }
    }
}

fn read(config: &VrmConfig, avatar: &Avatar, server: &AssetServer) -> Result<Preparing, String> {
    let bytes = |file: &str| std::fs::read(avatar.dir.join(file)).map_err(|e| e.to_string());
    let model = bytes(&config.model)?;
    glb::vrm_version(&model)?;
    let json = glb::json(&model)?;
    let look = &json["extensions"]["VRMC_vrm"]["lookAt"];
    let clip = |file: &str| match bytes(file).and_then(|clip| glb::vrma_version(&clip)) {
        Ok(()) => Some(server.load(assets::path(avatar.generation, file))),
        Err(reason) => {
            warn!("{file} is left out: {reason}");
            None
        }
    };
    Ok(Preparing {
        abilities: Abilities {
            presets: glb::presets(&json),
            looks_by_expression: look["type"] == "expression",
            eyes: look["offsetFromHeadBone"][1].as_f64().unwrap_or(0.06) as f32,
        },
        model: server.load(assets::path(avatar.generation, &config.model)),
        standing: server.load(assets::standing()),
        idle: config.idle.as_deref().and_then(clip),
        actions: config
            .actions
            .iter()
            .filter_map(|(name, file)| Some((name.clone(), clip(file)?)))
            .collect(),
        since: Instant::now(),
    })
}

/// Why an asset, or one that it needs, cannot be read.
fn broken<A: Asset>(server: &AssetServer, asset: &Handle<A>) -> Option<String> {
    if let LoadState::Failed(e) = server.load_state(asset) {
        return Some(e.to_string());
    }
    match server.recursive_dependency_load_state(asset) {
        RecursiveDependencyLoadState::Failed(e) => Some(e.to_string()),
        _ => None,
    }
}

/// Put the models whose files are all read, or found broken, on stage.
fn enter(
    mut commands: Commands,
    server: Res<AssetServer>,
    mut views: Query<(Entity, &mut Preparing, &RenderLayers, &mut Load)>,
) {
    for (view, mut preparing, layers, mut load) in &mut views {
        let late = || "the model's files take too long to read".to_owned();
        let late = (preparing.since.elapsed() > TIMEOUT).then(late);
        if let Some(reason) = broken(&server, &preparing.model).or(late) {
            *load = Load::Failed(reason);
            commands.entity(view).remove::<Preparing>();
            continue;
        }
        let clips = preparing.actions.values().chain(&preparing.idle);
        let read = |clip: &Handle<VrmaAsset>| {
            server.is_loaded_with_dependencies(clip) || broken(&server, clip).is_some()
        };
        if !server.is_loaded_with_dependencies(&preparing.model)
            || !clips.chain([&preparing.standing]).all(read)
        {
            continue;
        }
        let good = |clip: &Handle<VrmaAsset>| {
            let reason = broken(&server, clip);
            if let Some(reason) = &reason {
                warn!("an animation is left out: {reason}");
            }
            reason.is_none()
        };
        let idle = preparing.idle.take().filter(good);
        let idle = idle.unwrap_or_else(|| preparing.standing.clone());
        let actions = std::mem::take(&mut preparing.actions);

        let target = commands.spawn((Transform::default(), PropOf(view))).id();
        let model = commands
            .spawn((
                VrmHandle(preparing.model.clone()),
                LookAt::Target(target),
                OnLayers(layers.clone()),
                PropOf(view),
            ))
            .id();
        let mut clip = |handle| commands.spawn((VrmaHandle(handle), ChildOf(model))).id();
        let stage = Stage {
            abilities: preparing.abilities.clone(),
            model,
            target,
            idle: clip(idle),
            actions: actions
                .into_iter()
                .filter(|(_, handle)| good(handle))
                .map(|(name, handle)| (name, clip(handle)))
                .collect(),
            since: Instant::now(),
            settled: None,
            body: None,
            acting_until: None,
        };
        commands.entity(view).remove::<Preparing>().insert(stage);
    }
}

fn play(clip: Entity, repeat: RepeatAnimation, transition: Duration) -> PlayVrma {
    PlayVrma {
        vrma: clip,
        repeat,
        transition_duration: transition,
        reset_spring_bones: false,
    }
}

/// Start the idle pose once every clip fits, and show the model once it
/// stands in it.
fn settle(
    mut commands: Commands,
    mut views: Query<(Entity, &mut Stage, &mut Load, &mut ViewState)>,
    durations: Query<&VrmaDuration>,
    fitted: Query<(), With<Fitted>>,
    models: Query<&HeadBoneEntity>,
    rests: Query<&RestGlobalTransform>,
    bounds: Query<(&Aabb, &GlobalTransform)>,
    carried: Carried,
) {
    for (view, mut stage, mut load, mut state) in &mut views {
        if *load != Load::Loading {
            continue;
        }
        if stage.since.elapsed() > TIMEOUT {
            *load = Load::Failed("the model did not get ready".into());
            continue;
        }
        match stage.settled {
            None => {
                let ready = |clip: &Entity| fitted.contains(*clip);
                if ready(&stage.idle) && stage.actions.values().all(ready) {
                    let idle = play(stage.idle, RepeatAnimation::Forever, Duration::ZERO);
                    commands.trigger(idle);
                    stage.settled = Some(0);
                }
            }
            Some(ticks) if ticks < SETTLE => stage.settled = Some(ticks + 1),
            Some(_) => {
                let head = models.get(stage.model).ok();
                let Some((bone, rest)) = head.and_then(|h| Some((h.0, rests.get(h.0).ok()?)))
                else {
                    *load = Load::Failed("the model has no head bone".into());
                    continue;
                };
                let head = rest.0.translation();
                let top = carried
                    .children
                    .iter_descendants(stage.model)
                    .filter_map(|part| bounds.get(part).ok())
                    .map(|(aabb, at)| {
                        let top = aabb.center + aabb.half_extents;
                        at.transform_point(top.into()).y
                    })
                    .fold(0.0, f32::max);
                // Where it is at rest, however the idle pose holds the head.
                let on_head = carried.by(bone, stage.model).into_iter();
                let on_head = on_head.map(|point| rest.0.transform_point(point));
                match Body::new(head, top, on_head.collect()) {
                    Ok(body) => stage.body = Some(body),
                    Err(reason) => {
                        *load = Load::Failed(reason);
                        continue;
                    }
                }
                let length = |clip: &Entity| durations.get(*clip).map_or(Duration::ZERO, |d| d.0);
                let lengths = stage.actions.iter();
                let lengths = lengths.map(|(name, clip)| (name.clone(), length(clip)));
                commands
                    .entity(view)
                    .insert(ActionLengths(lengths.collect()));
                let actions: Vec<String> = stage.actions.keys().cloned().collect();
                *load = Load::Loaded(declared(&stage.abilities.presets, &actions));
                // Have the camera placed.
                state.set_changed();
            }
        }
    }
}

/// Keep each model's meshes to the layer of its view.
fn place(
    mut commands: Commands,
    meshes: Query<Entity, (With<Mesh3d>, Without<RenderLayers>)>,
    parents: Query<&ChildOf>,
    models: Query<&OnLayers>,
) {
    for mesh in &meshes {
        if let Some(layers) = parents
            .iter_ancestors(mesh)
            .find_map(|parent| models.get(parent).ok())
        {
            commands.entity(mesh).insert(layers.0.clone());
        }
    }
}

/// Keep faces movable. Bevy gives a mesh its morph targets only from the
/// second time it takes it up, and drops them whenever no camera sees the
/// mesh, which here is between any two pictures (bevyengine/bevy#25966). So
/// these meshes stay in sight, and are taken up anew each tick.
fn keep_morphs(
    mut commands: Commands,
    new: Query<Entity, (With<MeshMorphWeights>, Without<NoCpuCulling>)>,
    mut kept: Query<&mut NoCpuCulling, With<MeshMorphWeights>>,
) {
    for mesh in &new {
        commands.entity(mesh).insert(NoCpuCulling);
    }
    for mut mesh in &mut kept {
        mesh.set_changed();
    }
}

/// Apply the cues of the views drawn this tick.
fn act(
    mut commands: Commands,
    mut views: Query<
        (
            &mut Stage,
            &mut ViewState,
            &mut Transform,
            &mut Projection,
            Ref<Load>,
        ),
        Changed<ViewState>,
    >,
    mut targets: Query<&mut Transform, Without<Stage>>,
    durations: Query<&VrmaDuration>,
) {
    for (mut stage, mut state, mut camera, mut projection, load) in &mut views {
        let (Some(body), Load::Loaded(_)) = (&stage.body, &*load) else {
            continue;
        };
        let aspect = state.spec.width as f32 / state.spec.height as f32;
        *camera = match state.spec.framing {
            Framing::Face => framing::face(body.head, &body.carried, aspect, FOV),
            Framing::Full => framing::full(body.height, aspect, FOV),
        };
        *projection = Projection::Perspective(PerspectiveProjection {
            fov: FOV,
            aspect_ratio: aspect,
            ..default()
        });

        let gaze = state.cues.gaze;
        if let Ok(mut target) = targets.get_mut(stage.target) {
            let eyes = body.head + Vec3::Y * stage.abilities.eyes;
            // As far off as the camera of a face view.
            let ahead = body.head.y.max(0.1);
            target.translation = eyes + (gaze * LOOK).extend(1.0) * ahead;
        }
        let mut weights: Vec<(&str, f32)> =
            vec![("blink", state.cues.blink), ("aa", state.cues.mouth)];
        weights.extend(state.cues.emotions.iter().map(|(name, w)| (*name, *w)));
        if stage.abilities.looks_by_expression {
            weights.extend(look_weights(gaze));
        }
        weights.retain(|(name, _)| stage.abilities.presets.iter().any(|p| p == name));
        commands.trigger(SetExpressions::from_iter(stage.model, weights));

        // Taken without a change, which would bring the view back here.
        let action = state.bypass_change_detection().cues.action.take();
        let now = Instant::now();
        if stage.acting_until.is_some_and(|until| now >= until) {
            stage.acting_until = None;
            commands.trigger(play(stage.idle, RepeatAnimation::Forever, TRANSITION));
        }
        if let Some(name) = action
            && stage.acting_until.is_none()
        {
            let Some(clip) = stage.actions.get(&name).copied() else {
                warn!("the model has no action {name:?}");
                continue;
            };
            let length = durations.get(clip).map_or(Duration::ZERO, |d| d.0);
            commands.trigger(play(clip, RepeatAnimation::Never, TRANSITION));
            // The way back overlaps the action's end.
            stage.acting_until = now.checked_add(length.saturating_sub(TRANSITION));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(of: &[&str]) -> Vec<String> {
        of.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_model_with_its_head_in_the_ground_is_refused() {
        let body = Body::new(Vec3::new(0.0, 1.4, 0.0), 9.0, Vec::new())
            .ok()
            .unwrap();
        assert_eq!(body.height, 1.4 * 1.8);
        for y in [-0.1, 0.0, f32::NAN, f32::INFINITY] {
            let refused = Body::new(Vec3::new(0.0, y, 0.0), 1.6, Vec::new());
            assert!(refused.err().is_some_and(|e| e.contains("head")), "{y}");
        }
    }

    #[test]
    fn declared_keeps_only_presets() {
        let caps = declared(
            &strings(&["happy", "blink", "aa", "Joy"]),
            &strings(&["wave", "bow"]),
        );
        assert_eq!(caps.expressions, ["neutral", "happy"]);
        assert_eq!(caps.actions, ["bow", "wave"]);
        assert!(caps.poses.is_empty());
    }

    #[test]
    fn missing_blink_is_reported_once() {
        let mut said = Said::default();
        assert_eq!(said.missing("a.vrm", &strings(&["aa"])), ["blink"]);
        assert!(said.missing("a.vrm", &strings(&["aa"])).is_empty());
        assert_eq!(said.missing("b.vrm", &strings(&[])), ["blink", "aa"]);
        assert!(said.missing("c.vrm", &strings(&["aa", "blink"])).is_empty());
    }

    #[test]
    fn looking_with_expressions_mirrors_left_and_right() {
        // The viewer's right is the character's left.
        assert_eq!(
            look_weights(Vec2::new(0.5, -1.0)),
            [
                ("lookLeft", 0.5),
                ("lookRight", 0.0),
                ("lookUp", 0.0),
                ("lookDown", 1.0)
            ]
        );
    }
}
