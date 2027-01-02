//! The windowless bevy app: views, their cameras, and reading frames back.
//!
//! A view is an entity with a [`ViewState`], a camera drawing into an image
//! of its own, and [`RenderLayers`] of its own, so that a renderer's models
//! show in one view only. A renderer is a plugin that spawns what it draws
//! for the views whose [`ViewState::renderer`] is its own, and answers in
//! their [`Load`].

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::{Component as PathPart, Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use bevy::app::{AppExit, NoopPluginGroup, PluginGroupBuilder};
use bevy::camera::RenderTarget;
use bevy::camera::visibility::RenderLayers;
use bevy::core_pipeline::tonemapping::{DebandDither, Tonemapping};
use bevy::prelude::*;
use bevy::render::RenderPlugin;
use bevy::render::gpu_readback::{ReadbackComplete, ReadbackOnce};
use bevy::render::render_resource::{TextureFormat, TextureUsages};
use bevy::window::ExitCondition;
use sapphire_agent_core::render::{AudioTag, FromWorker, Renderer, ToWorker, ViewSpec, choose};
use sapphire_agent_core::{AvatarCaps, AvatarConfig};
use tracing::{error, warn};

use crate::Options;
use crate::cues::{Behaviour, Cues};
use crate::encode::{Coverage, encode, unpad};
use crate::io::{FrameBytes, Outbox};

/// The longest side of a view, in pixels.
const MAX_SIDE: u32 = 4096;
/// The fastest any view is drawn.
const MAX_FPS: u32 = 60;
/// How often the app runs while a frame is on its way back or a model loads.
const POLL: Duration = Duration::from_millis(4);
/// The most frames of a view that are on their way back at once. A GPU that
/// cannot keep up draws fewer instead of ever later ones.
const MAX_WAITING: usize = 3;
/// A frame not back by now will not come (its view's image was not ready).
const LOST: Duration = Duration::from_secs(2);

/// The number the agent gave the view.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ViewId(pub u32);

/// What a view shows.
#[derive(Component, Clone, Debug)]
pub(crate) struct ViewState {
    pub spec: ViewSpec,
    /// `None` when the avatar has nothing for this view.
    pub renderer: Option<Renderer>,
    pub cues: Cues,
}

/// How far a view's renderer has got.
#[derive(Component, Clone, Debug, PartialEq)]
pub(crate) enum Load {
    Loading,
    Loaded(AvatarCaps),
    Failed(String),
}

/// On what a renderer spawned for a view, which goes when the view does.
#[derive(Component)]
#[relationship(relationship_target = Props)]
pub(crate) struct PropOf(pub Entity);

#[derive(Component)]
#[relationship_target(relationship = PropOf, linked_spawn)]
pub(crate) struct Props(Vec<Entity>);

/// How long each action of a view's model takes, set by its renderer.
#[derive(Component, Default)]
pub(crate) struct ActionLengths(pub BTreeMap<String, Duration>);

/// The picture a view is drawn into, and when it is next due.
#[derive(Component)]
pub(crate) struct Canvas {
    pub image: Handle<Image>,
    due: Instant,
    /// Whether this tick draws it.
    drawing: bool,
    /// The last frame sent, to skip a repeat.
    sent: Option<u64>,
}

/// On a view that is loading to take the place of the one it names.
#[derive(Component)]
struct Replaces(Entity);

/// A frame on its way back from the GPU.
#[derive(Component)]
struct Shot {
    view: Entity,
    size: UVec2,
    tag: Option<AudioTag>,
    taken: Instant,
}

/// The order of a tick, in `Update`.
#[derive(SystemSet, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Tick {
    /// Commands change views.
    Receive,
    /// Due views get the cues of their next frame.
    Behave,
    /// Renderers load and pose their models.
    Draw,
    /// Loaded views are announced, and due ones photographed.
    Shoot,
}

#[derive(Resource, Default)]
struct Inbox(VecDeque<ToWorker>);

/// How the character of each view behaves. Kept apart from the views'
/// entities, which a reload replaces.
#[derive(Resource)]
struct Cast {
    start: Instant,
    views: HashMap<u32, Behaviour>,
    /// Views that hold still for a picture, and how.
    held: HashMap<u32, Cues>,
}

impl Default for Cast {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            views: HashMap::new(),
            held: HashMap::new(),
        }
    }
}

#[derive(Resource, Clone)]
struct Out(Arc<Outbox>);

/// The folder the avatar lives in, and what its `avatar.toml` said.
#[derive(Resource)]
pub(crate) struct Avatar {
    pub dir: PathBuf,
    pub config: Result<AvatarConfig, String>,
    /// How often it was read again; see [`crate::assets`].
    pub generation: u32,
}

impl Avatar {
    fn read(dir: PathBuf, generation: u32) -> Self {
        let config = read_config(&dir);
        Self {
            dir,
            config,
            generation,
        }
    }

    /// The renderer for a view, or why it has none.
    fn renderer(&self, spec: &ViewSpec) -> Result<Renderer, String> {
        let config = self.config.as_ref().map_err(Clone::clone)?;
        choose(config, spec.mode).ok_or_else(|| {
            if *config == AvatarConfig::default() {
                "no avatar is set up".to_owned()
            } else {
                "the avatar has nothing for this display mode".to_owned()
            }
        })
    }
}

fn read_config(dir: &Path) -> Result<AvatarConfig, String> {
    let text = match std::fs::read_to_string(dir.join("avatar.toml")) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(AvatarConfig::default()),
        Err(e) => return Err(format!("avatar.toml: {e}")),
    };
    let config: AvatarConfig = toml::from_str(&text).map_err(|e| format!("avatar.toml: {e}"))?;
    config.check()?;
    if let Some(path) = config.paths().into_iter().find(|p| !is_inside(p)) {
        return Err(format!("{path:?} is not inside the avatar folder"));
    }
    Ok(config)
}

/// Whether a config path stays inside the folder it is joined to.
fn is_inside(path: &str) -> bool {
    Path::new(path)
        .components()
        .all(|part| matches!(part, PathPart::Normal(_)))
}

fn check_spec(spec: &ViewSpec) -> Result<(), String> {
    let ok = 1..=MAX_SIDE;
    if ok.contains(&spec.width) && ok.contains(&spec.height) {
        Ok(())
    } else {
        Err(format!(
            "a view of {}x{} is outside 1..={MAX_SIDE}",
            spec.width, spec.height
        ))
    }
}

/// Draw until the commands end.
pub(crate) fn run(options: &Options, commands: Receiver<ToWorker>, outbox: Arc<Outbox>) -> AppExit {
    let mut app = build(options, outbox);
    app.set_runner(move |app| drive(app, &commands));
    app.run()
}

/// Give the app a command to apply at its next tick.
pub(crate) fn post(app: &mut App, message: ToWorker) {
    app.world_mut().resource_mut::<Inbox>().0.push_back(message);
}

/// Have a view show just these cues from its next frame on.
pub(crate) fn hold(app: &mut App, view: u32, cues: Cues) {
    app.world_mut()
        .resource_mut::<Cast>()
        .held
        .insert(view, cues);
}

/// How long an action takes in a view; zero when it has none.
pub(crate) fn action_length(app: &mut App, view: u32, action: &str) -> Duration {
    let mut views = app.world_mut().query::<(&ViewId, &ActionLengths)>();
    views
        .iter(app.world())
        .filter(|(id, _)| id.0 == view)
        .find_map(|(_, lengths)| lengths.0.get(action).copied())
        .unwrap_or_default()
}

/// What drawing takes of bevy. Not `DefaultPlugins`: in the desktop app's
/// binary, whose window is bevy's as well, those come with winit, which panics
/// where there is no display.
fn plugins() -> PluginGroupBuilder {
    PluginGroupBuilder::start::<NoopPluginGroup>()
        .add(bevy::app::PanicHandlerPlugin)
        .add(bevy::app::TaskPoolPlugin::default())
        .add(bevy::diagnostic::FrameCountPlugin)
        .add(bevy::time::TimePlugin)
        .add(TransformPlugin)
        .add(bevy::diagnostic::DiagnosticsPlugin)
        .add(bevy::input::InputPlugin)
        // The renderer looks for windows, of which there are none.
        .add(WindowPlugin {
            primary_window: None,
            exit_condition: ExitCondition::DontExit,
            ..default()
        })
        .add(bevy::a11y::AccessibilityPlugin)
        .add(AssetPlugin::default())
        .add(bevy::world_serialization::WorldSerializationPlugin)
        .add(RenderPlugin {
            // Never a frame without a part whose shader is not ready.
            synchronous_pipeline_compilation: true,
            ..default()
        })
        .add(ImagePlugin::default())
        .add(bevy::mesh::MeshPlugin)
        .add(bevy::camera::CameraPlugin)
        .add(bevy::light::LightPlugin)
        .add(bevy::render::pipelined_rendering::PipelinedRenderingPlugin)
        .add(bevy::core_pipeline::CorePipelinePlugin)
        // `SpritePlugin` lays out text when the build has it, and needs this.
        .add(bevy::text::TextPlugin)
        .add(bevy::sprite::SpritePlugin)
        .add(bevy::sprite_render::SpriteRenderPlugin)
        .add(bevy::gltf::GltfPlugin::default())
        .add(bevy::pbr::PbrPlugin::default())
        .add(bevy::animation::AnimationPlugin)
}

/// The app, not started yet.
pub(crate) fn build(options: &Options, outbox: Arc<Outbox>) -> App {
    let mut app = App::new();
    crate::assets::register(&mut app, options.avatar_dir.clone());
    app.add_plugins(plugins())
        .add_plugins((
            crate::vrm::VrmRenderer,
            crate::puppet::PuppetRenderer,
            crate::sprite::SpriteRenderer,
        ))
        .insert_resource(ClearColor(Color::NONE))
        .insert_resource(Avatar::read(options.avatar_dir.clone(), 0))
        .insert_resource(Out(outbox))
        .init_resource::<Inbox>()
        .init_resource::<Cast>()
        .configure_sets(
            Update,
            (Tick::Receive, Tick::Behave, Tick::Draw, Tick::Shoot).chain(),
        )
        .add_systems(
            Update,
            (
                receive.in_set(Tick::Receive),
                behave.in_set(Tick::Behave),
                (settle, shoot).chain().in_set(Tick::Shoot),
            ),
        )
        .add_observer(developed);
    app
}

/// Wait for the plugins to get ready.
pub(crate) fn start(app: &mut App) {
    while app.plugins_state() == bevy::app::PluginsState::Adding {
        bevy::tasks::tick_global_task_pools_on_main_thread();
    }
    app.finish();
    app.cleanup();
}

/// Run the app when a frame is due or a command arrives, and otherwise sleep:
/// with no view open nothing is drawn.
fn drive(mut app: App, commands: &Receiver<ToWorker>) -> AppExit {
    start(&mut app);
    loop {
        app.update();
        if let Some(exit) = app.should_exit() {
            return exit;
        }
        let first = match next_wake(app.world_mut()) {
            Some(at) => match commands.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(message) => Some(message),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return AppExit::Success,
            },
            None => match commands.recv() {
                Ok(message) => Some(message),
                Err(_) => return AppExit::Success,
            },
        };
        let mut inbox = app.world_mut().resource_mut::<Inbox>();
        inbox.0.extend(first);
        loop {
            match commands.try_recv() {
                Ok(message) => inbox.0.push_back(message),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return AppExit::Success,
            }
        }
    }
}

/// When the app next has something to do; `None` until a command.
fn next_wake(world: &mut World) -> Option<Instant> {
    let mut views = world.query::<(&Canvas, &Load, Has<Replaces>)>();
    let mut loading = false;
    let mut due = None;
    for (canvas, load, replaces) in views.iter(world) {
        loading |= *load == Load::Loading;
        if !replaces {
            due = Some(due.map_or(canvas.due, |d: Instant| d.min(canvas.due)));
        }
    }
    let waiting = world.query::<&Shot>().iter(world).next().is_some();
    let poll = (waiting || loading).then(|| Instant::now() + POLL);
    due.into_iter().chain(poll).min()
}

fn target(images: &mut Assets<Image>, spec: &ViewSpec) -> Handle<Image> {
    let mut image =
        Image::new_target_texture(spec.width, spec.height, TextureFormat::Rgba8UnormSrgb, None);
    image.texture_descriptor.usage |= TextureUsages::COPY_SRC;
    image.texture_descriptor.view_formats = &[crate::puppet::PLAIN];
    images.add(image)
}

fn clear_color(spec: &ViewSpec) -> ClearColorConfig {
    ClearColorConfig::Custom(
        spec.background
            .map_or(Color::NONE, |[r, g, b]| Color::srgb_u8(r, g, b)),
    )
}

/// Apply the commands that arrived since the last tick.
fn receive(world: &mut World) {
    while let Some(message) = world.resource_mut::<Inbox>().0.pop_front() {
        match message {
            ToWorker::Open { view, spec } => {
                close(world, view);
                let behaviour = Behaviour::new(revert(&spec), fastrand::Rng::new());
                world.resource_mut::<Cast>().views.insert(view, behaviour);
                open(world, view, spec, None);
            }
            ToWorker::Update { view, spec } => update(world, view, spec),
            ToWorker::Close { view } => close(world, view),
            ToWorker::Reload => {
                let avatar = world.resource::<Avatar>();
                let avatar = Avatar::read(avatar.dir.clone(), avatar.generation.wrapping_add(1));
                world.insert_resource(avatar);
                for (entity, view, spec) in live(world) {
                    replace(world, entity, view, spec);
                }
            }
            ToWorker::Ping { n } => world.resource::<Out>().0.send(FromWorker::Pong { n }),
            ToWorker::Expression { view, .. }
            | ToWorker::Pose { view, .. }
            | ToWorker::Action { view, .. }
            | ToWorker::TurnStarted { view }
            | ToWorker::TurnFinished { view }
            | ToWorker::Neutral { view }
            | ToWorker::Mood { view, .. }
            | ToWorker::Mouth { view, .. }
            | ToWorker::MouthEnd { view }
            | ToWorker::Look { view, .. } => {
                let cast = &mut *world.resource_mut::<Cast>();
                let now = cast.start.elapsed();
                // A view that was just closed is not worth a word.
                if let Some(behaviour) = cast.views.get_mut(&view) {
                    behaviour.apply(now, &message);
                }
            }
        }
    }
}

fn revert(spec: &ViewSpec) -> Duration {
    Duration::from_secs(spec.revert_secs.into())
}

/// The views on show: entity, number and spec.
fn live(world: &mut World) -> Vec<(Entity, u32, ViewSpec)> {
    world
        .query_filtered::<(Entity, &ViewId, &ViewState), Without<Replaces>>()
        .iter(world)
        .map(|(entity, id, state)| (entity, id.0, state.spec.clone()))
        .collect()
}

fn report(world: &World, view: u32, reason: String) {
    warn!(view, "{reason}");
    world
        .resource::<Out>()
        .0
        .send(FromWorker::ViewError { view, reason });
}

/// Despawn every entity of a view, and drop its waiting frames.
fn close(world: &mut World, view: u32) {
    let entities: Vec<Entity> = world
        .query::<(Entity, &ViewId)>()
        .iter(world)
        .filter(|(_, id)| id.0 == view)
        .map(|(entity, _)| entity)
        .collect();
    for entity in entities {
        world.despawn(entity);
    }
    world.resource_mut::<Cast>().views.remove(&view);
    world.resource::<Out>().0.forget(view);
}

/// Start loading the avatar again beside the view on show, which stays until
/// the new one is ready.
fn replace(world: &mut World, old: Entity, view: u32, spec: ViewSpec) {
    let stale: Vec<Entity> = world
        .query::<(Entity, &Replaces)>()
        .iter(world)
        .filter(|(_, replaces)| replaces.0 == old)
        .map(|(entity, _)| entity)
        .collect();
    for entity in stale {
        world.despawn(entity);
    }
    open(world, view, spec, Some(old));
}

fn open(world: &mut World, view: u32, spec: ViewSpec, replaces: Option<Entity>) {
    if let Err(reason) = check_spec(&spec) {
        return report(world, view, reason);
    }
    let (renderer, load) = match world.resource::<Avatar>().renderer(&spec) {
        Ok(renderer) => (Some(renderer), Load::Loading),
        Err(reason) => (None, Load::Failed(reason)),
    };
    let used: Vec<RenderLayers> = world
        .query_filtered::<&RenderLayers, With<ViewId>>()
        .iter(world)
        .cloned()
        .collect();
    // Layer 0 is where whatever has no layer shows.
    let layer = (1..)
        .map(RenderLayers::layer)
        .find(|layer| !used.contains(layer))
        .expect("layers do not run out");
    let image = target(&mut world.resource_mut::<Assets<Image>>(), &spec);
    let mut entity = world.spawn((
        ViewId(view),
        Camera {
            clear_color: clear_color(&spec),
            is_active: false,
            ..default()
        },
        RenderTarget::Image(image.clone().into()),
        Tonemapping::None,
        DebandDither::Disabled,
        layer,
        Transform::default(),
        Visibility::default(),
        Canvas {
            image,
            due: Instant::now(),
            drawing: false,
            sent: None,
        },
        load,
    ));
    match renderer {
        Some(Renderer::Vrm) => entity.insert(Camera3d::default()),
        _ => entity.insert(Camera2d),
    };
    if let Some(old) = replaces {
        entity.insert(Replaces(old));
    }
    entity.insert(ViewState {
        spec,
        renderer,
        cues: Cues::default(),
    });
}

fn update(world: &mut World, view: u32, spec: ViewSpec) {
    if let Err(reason) = check_spec(&spec) {
        return report(world, view, reason);
    }
    let Some((entity, _, old)) = live(world).into_iter().find(|(_, id, _)| *id == view) else {
        return report(world, view, "the view is not open".into());
    };
    if let Some(behaviour) = world.resource_mut::<Cast>().views.get_mut(&view) {
        behaviour.set_revert(revert(&spec));
    }
    // What is on show takes the new spec whatever the avatar has for it.
    refit(world, entity, &spec);
    let shown = world.get::<ViewState>(entity).and_then(|s| s.renderer);
    let next = world
        .query::<(Entity, &Replaces, &ViewState)>()
        .iter(world)
        .find(|(_, replaces, _)| replaces.0 == entity)
        .map(|(next, _, state)| (next, state.renderer));
    if let Some((next, _)) = next {
        refit(world, next, &spec);
    }
    let wanted = match world.resource::<Avatar>().renderer(&spec) {
        Ok(renderer) => Some(renderer),
        // A resize is no news about the avatar.
        Err(_) if spec.mode == old.mode => return,
        Err(reason) => return report(world, view, reason),
    };
    match next {
        // Already on its way.
        Some((_, renderer)) if renderer == wanted => {}
        // Changed back before the other was ready.
        Some((next, _)) if shown == wanted => {
            world.despawn(next);
        }
        None if shown == wanted => {}
        _ => replace(world, entity, view, spec),
    }
}

/// Give a view another size, background or pace.
fn refit(world: &mut World, entity: Entity, spec: &ViewSpec) {
    let Some(mut state) = world.get_mut::<ViewState>(entity) else {
        return;
    };
    let old = std::mem::replace(&mut state.spec, spec.clone());
    if (spec.width, spec.height) != (old.width, old.height) {
        let image = target(&mut world.resource_mut::<Assets<Image>>(), spec);
        world
            .entity_mut(entity)
            .insert(RenderTarget::Image(image.clone().into()));
        if let Some(mut canvas) = world.get_mut::<Canvas>(entity) {
            canvas.image = image;
            canvas.sent = None;
        }
    }
    if let Some(mut camera) = world.get_mut::<Camera>(entity) {
        camera.clear_color = clear_color(spec);
    }
}

/// Pick the views to draw this tick, and move their characters on.
fn behave(
    mut cast: ResMut<Cast>,
    shots: Query<&Shot>,
    mut views: Query<(
        Entity,
        &ViewId,
        &mut ViewState,
        &mut Canvas,
        &mut Camera,
        &Load,
        Has<Replaces>,
    )>,
) {
    let now = Instant::now();
    let cast = &mut *cast;
    for (view, id, mut state, mut canvas, mut camera, load, replaces) in &mut views {
        let mut due = !replaces && now >= canvas.due;
        if due && shots.iter().filter(|shot| shot.view == view).count() >= MAX_WAITING {
            due = false;
            canvas.due = now + POLL;
        }
        canvas.drawing = due;
        if camera.is_active != due {
            camera.is_active = due;
        }
        if !due {
            continue;
        }
        let period = Duration::from_secs(1) / state.spec.max_fps.clamp(1, MAX_FPS);
        // Keep the beat, but do not catch up on frames that were missed.
        canvas.due = (canvas.due + period).max(now);
        // What is asked of a model while it loads waits for it.
        if *load == Load::Loading {
            continue;
        }
        if let Some(held) = cast.held.get_mut(&id.0) {
            state.cues = held.clone();
            held.action = None;
        } else if let Some(behaviour) = cast.views.get_mut(&id.0) {
            state.cues = behaviour.step(now.duration_since(cast.start));
        }
    }
}

/// Announce the views whose renderer finished loading or failed, and put a
/// loaded replacement on show.
fn settle(
    mut commands: Commands,
    out: Res<Out>,
    changed: Query<(Entity, &ViewId, &ViewState, &Load, Option<&Replaces>), Changed<Load>>,
) {
    for (entity, id, state, load, replaces) in &changed {
        match (load, state.renderer) {
            (Load::Loaded(caps), Some(renderer)) => {
                if let Some(old) = replaces {
                    commands.entity(old.0).try_despawn();
                    commands.entity(entity).remove::<Replaces>();
                }
                out.0.send(FromWorker::Loaded {
                    view: id.0,
                    renderer,
                    caps: caps.clone(),
                });
            }
            (Load::Failed(reason), _) => {
                warn!(view = id.0, "{reason}");
                // The old picture stays.
                if replaces.is_some() {
                    commands.entity(entity).try_despawn();
                }
                out.0.send(FromWorker::ViewError {
                    view: id.0,
                    reason: reason.clone(),
                });
            }
            _ => {}
        }
    }
}

/// Ask for the pictures of the views drawn this tick.
fn shoot(
    mut commands: Commands,
    views: Query<(Entity, &ViewState, &Canvas)>,
    lost: Query<(Entity, &Shot)>,
) {
    let now = Instant::now();
    for (entity, state, canvas) in &views {
        if canvas.drawing {
            commands.spawn((
                ReadbackOnce::texture(canvas.image.clone()),
                Shot {
                    view: entity,
                    size: UVec2::new(state.spec.width, state.spec.height),
                    tag: state.cues.tag,
                    taken: now,
                },
            ));
        }
    }
    for (entity, shot) in &lost {
        if now.duration_since(shot.taken) > LOST {
            commands.entity(entity).try_despawn();
        }
    }
}

/// A picture is back: encode and queue it, unless it repeats the last one.
fn developed(
    mut picture: On<ReadbackComplete>,
    mut commands: Commands,
    shots: Query<&Shot>,
    mut views: Query<(&ViewId, &ViewState, &mut Canvas)>,
    out: Res<Out>,
) {
    let Ok(shot) = shots.get(picture.entity) else {
        return;
    };
    commands.entity(picture.entity).try_despawn();
    let Ok((id, state, mut canvas)) = views.get_mut(shot.view) else {
        return;
    };
    // Taken before the view was resized.
    if (state.spec.width, state.spec.height) != (shot.size.x, shot.size.y) {
        return;
    }
    let Some(px) = unpad(std::mem::take(&mut picture.data), shot.size.x, shot.size.y) else {
        error!(view = id.0, "a frame came back with the wrong size");
        return;
    };
    let mut hasher = DefaultHasher::new();
    (&px, state.spec.format as u8).hash(&mut hasher);
    let hash = hasher.finish();
    if shot.tag.is_none() && canvas.sent == Some(hash) {
        return;
    }
    let coverage = match state.renderer {
        Some(Renderer::Puppet) => Coverage::Bytes,
        _ => Coverage::Linear,
    };
    match encode(px, shot.size.x, shot.size.y, coverage, state.spec.format) {
        Ok((rect, bytes)) => {
            canvas.sent = Some(hash);
            out.0.push(
                id.0,
                shot.tag,
                FrameBytes {
                    size: shot.size.to_array(),
                    rect,
                    format: state.spec.format,
                    bytes,
                },
            );
        }
        Err(e) => error!(view = id.0, "a frame could not be encoded: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::system::RunSystemOnce as _;

    #[test]
    fn a_config_path_stays_in_the_folder() {
        assert!(is_inside("vrm/サフィーナ.vrm"));
        for path in ["../a.vrm", "vrm/../../a.vrm", "/etc/a.vrm"] {
            assert!(!is_inside(path), "{path}");
        }
    }

    /// Whether a view that is due is drawn with this many of its frames still
    /// on their way back, and when it is due next.
    fn drawn_with(waiting: usize) -> (bool, Instant) {
        let mut world = World::new();
        world.init_resource::<Cast>();
        let spec = ViewSpec {
            width: 1,
            height: 1,
            framing: sapphire_agent_core::render::Framing::Face,
            mode: sapphire_agent_core::render::DisplayMode::Auto,
            background: None,
            max_fps: 60,
            format: sapphire_agent_core::render::FrameFormat::Jpeg,
            revert_secs: 0,
        };
        let state = ViewState {
            spec,
            renderer: None,
            cues: Cues::default(),
        };
        let canvas = Canvas {
            image: Handle::default(),
            due: Instant::now(),
            drawing: true,
            sent: None,
        };
        let load = Load::Failed(String::new());
        let view = world
            .spawn((ViewId(1), state, canvas, Camera::default(), load))
            .id();
        // Another view's do not count.
        let other = world.spawn_empty().id();
        for view in std::iter::repeat_n(view, waiting).chain([other; 9]) {
            world.spawn(Shot {
                view,
                size: UVec2::ONE,
                tag: None,
                taken: Instant::now(),
            });
        }
        world.run_system_once(behave).unwrap();
        let canvas = world.get::<Canvas>(view).unwrap();
        assert_eq!(world.get::<Camera>(view).unwrap().is_active, canvas.drawing);
        (canvas.drawing, canvas.due)
    }

    /// Or a GPU that cannot keep up gets ever further behind.
    #[test]
    fn a_view_waits_for_its_frames_to_come_back() {
        assert!(drawn_with(0).0);
        assert!(drawn_with(2).0);
        let start = Instant::now();
        let (drawn, due) = drawn_with(3);
        assert!(!drawn);
        // Soon, but the app may sleep until then.
        assert!(due > start && due < Instant::now() + Duration::from_millis(100));
    }

    /// In the desktop app's binary bevy comes with winit, which panics without
    /// a display. It shows when that crate is tested together with this one.
    #[test]
    #[ignore = "needs a GPU"]
    fn nothing_asks_for_a_display() {
        let options = Options {
            avatar_dir: std::env::temp_dir(),
            allow_software: true,
        };
        let app = build(&options, Arc::default());
        let components = app.world().components();
        let mut names = components
            .iter_registered()
            .map(|(_, c)| c.name().to_string());
        assert_eq!(names.find(|name| name.contains("winit")), None);
    }

    #[test]
    fn an_avatar_that_is_not_there_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_config(dir.path()), Ok(AvatarConfig::default()));
        std::fs::write(dir.path().join("avatar.toml"), "[vrm]\nmodel = \"\"").unwrap();
        assert!(read_config(dir.path()).unwrap_err().contains("vrm.model"));
        std::fs::write(dir.path().join("avatar.toml"), "[vrm").unwrap();
        assert!(read_config(dir.path()).unwrap_err().contains("avatar.toml"));
    }
}
