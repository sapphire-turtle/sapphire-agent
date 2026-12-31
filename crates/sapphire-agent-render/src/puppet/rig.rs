//! A puppet and what moves it: its animations, its expressions, and the
//! cues.

use std::collections::BTreeMap;
use std::time::Duration;

use ayatsuri_core::{Puppet, anim};
use ayatsuri_format::model::{DeformerKind, Model};
use ayatsuri_format::payload::{Animation, CurveTarget, Expression, ExpressionBlend};
use image::RgbaImage;
use sapphire_agent_core::{AvatarCaps, PuppetConfig, SPRITE_EXPRESSIONS};

use crate::cues::Cues;
use crate::texture;

/// Seconds an action takes to arrive and to go.
const FADE: f32 = 0.2;
/// The longest step, in seconds; what a pause was longer is lost.
const MAX_STEP: f32 = 0.1;
/// How far the head turns with the eyes, in degrees.
const HEAD_TURN: f32 = 10.0;
/// The most draw orders a group may tell apart. The runtime keeps a slot for
/// each, and a file could ask for billions.
const MAX_ORDERS: i64 = 1 << 20;

const EYES_OPEN: [&str; 2] = ["ParamEyeLOpen", "ParamEyeROpen"];
const MOUTH_OPEN: &str = "ParamMouthOpenY";
/// What the gaze moves: along x or y, and how far.
const GAZE: [(&str, usize, f32); 4] = [
    ("ParamEyeBallX", 0, 1.0),
    ("ParamEyeBallY", 1, 1.0),
    ("ParamAngleX", 0, HEAD_TURN),
    ("ParamAngleY", 1, HEAD_TURN),
];

/// The parameters behind the cues; `None` where the model lacks one.
struct Controls {
    eyes: [Option<usize>; 2],
    mouth: Option<usize>,
    gaze: [Option<usize>; 4],
}

/// The part of an animation that plays.
struct Clip {
    animation: Animation,
    start: f32,
    /// In seconds.
    length: f32,
    /// What each curve moves: a parameter or a part, by number.
    moves: Vec<Option<(CurveTarget, usize)>>,
    /// Parameters whose physics is already in the animation.
    baked: Vec<usize>,
}

/// An expression's parameters, by number.
type Face = Vec<(usize, f32, ExpressionBlend)>;

pub struct Rig {
    puppet: Puppet,
    textures: Vec<RgbaImage>,
    controls: Controls,
    missing: Vec<&'static str>,
    faces: BTreeMap<&'static str, Face>,
    idle: Option<Clip>,
    /// Seconds into the idle animation.
    idle_at: f32,
    actions: BTreeMap<String, Clip>,
    /// The action playing, and seconds into it.
    acting: Option<(String, f32)>,
    /// The parameters as they are made up, before physics.
    values: Vec<f32>,
}

/// Read an `.aom` file and find what the config names in it.
pub fn load(bytes: &[u8], config: &PuppetConfig) -> Result<Rig, String> {
    let payload = ayatsuri_format::read::read(bytes).map_err(|e| e.to_string())?;
    let model = payload.model;
    check(&model, payload.textures.len())?;
    let mut textures = Vec::new();
    for (n, bytes) in payload.textures.iter().enumerate() {
        textures.push(texture::read(bytes).map_err(|e| format!("texture {n}: {e}"))?);
    }

    let find = |key: &str, name: &str| {
        let found = payload.animations.iter().find(|a| a.name == name);
        found
            .map(|animation| Clip::new(animation, &model))
            .ok_or_else(|| format!("{key}: the model has no animation {name:?}"))
    };
    let idle = config.idle.as_deref();
    let idle = idle.map(|name| find("puppet.idle", name)).transpose()?;
    let mut actions = BTreeMap::new();
    for (key, name) in &config.actions {
        actions.insert(key.clone(), find(&format!("puppet.actions.{key}"), name)?);
    }
    let mut faces = BTreeMap::new();
    for key in SPRITE_EXPRESSIONS {
        let configured = config.expressions.get(key);
        let name = configured.map_or(key, String::as_str);
        let named = |e: &&Expression| match configured {
            Some(_) => e.name == name,
            None => e.name.eq_ignore_ascii_case(name),
        };
        match payload.expressions.iter().find(named) {
            Some(expression) => {
                faces.insert(key, resolve(expression, &model));
            }
            None if configured.is_some() => {
                return Err(format!(
                    "puppet.expressions.{key}: the model has no expression {name:?}"
                ));
            }
            None => {}
        }
    }

    let mut missing = Vec::new();
    let mut control = |id: &'static str| {
        let found = param_at(&model, id);
        if found.is_none() {
            missing.push(id);
        }
        found
    };
    let controls = Controls {
        eyes: EYES_OPEN.map(&mut control),
        mouth: control(MOUTH_OPEN),
        gaze: GAZE.map(|(id, ..)| control(id)),
    };
    let mut puppet = Puppet::new(model);
    puppet.update();
    Ok(Rig {
        values: Vec::with_capacity(puppet.model().parameters.len()),
        puppet,
        textures,
        controls,
        missing,
        faces,
        idle,
        idle_at: 0.0,
        actions,
        acting: None,
    })
}

/// Refuse a model the runtime or the GPU would choke on.
fn check(model: &Model, textures: usize) -> Result<(), String> {
    let canvas = &model.canvas;
    let sizes = [canvas.width, canvas.height, canvas.pixels_per_unit];
    let origin = [canvas.origin_x, canvas.origin_y];
    if !sizes.iter().all(|x| x.is_finite() && *x > 0.0) || !origin.iter().all(|x| x.is_finite()) {
        return Err(format!(
            "the canvas is {}x{} at {} pixels per unit",
            canvas.width, canvas.height, canvas.pixels_per_unit
        ));
    }
    for p in &model.parameters {
        if !(p.min.is_finite() && p.max.is_finite() && p.min <= p.max && p.default.is_finite()) {
            return Err(format!("parameter {:?} has no proper range", p.id));
        }
    }
    for mesh in &model.art_meshes {
        let vertices = mesh.vertex_count as usize;
        if mesh.texture as usize >= textures {
            let texture = mesh.texture;
            return Err(format!(
                "mesh {:?} uses texture {texture} of {textures}",
                mesh.id
            ));
        }
        if mesh.uvs.len() != vertices * 2 || mesh.indices.iter().any(|i| *i as usize >= vertices) {
            return Err(format!("mesh {:?} does not add up", mesh.id));
        }
    }
    for deformer in &model.deformers {
        if let DeformerKind::Warp(warp) = &deformer.kind
            && warp.grid_points().saturating_mul(2) > warp.positions.len()
        {
            return Err(format!("deformer {:?} does not add up", deformer.id));
        }
    }
    let orders = |min: i32, max: i32| i64::from(max) - i64::from(min);
    let mut groups = model.draw_groups.iter();
    if groups.any(|g| orders(g.min_order, g.max_order) > MAX_ORDERS) {
        return Err("a draw order group is too wide".into());
    }
    Ok(())
}

fn param_at(model: &Model, id: &str) -> Option<usize> {
    model.parameters.iter().position(|p| p.id == id)
}

fn resolve(expression: &Expression, model: &Model) -> Face {
    let params = expression.params.iter();
    params
        .filter_map(|p| Some((param_at(model, &p.id)?, p.value, p.blend)))
        .collect()
}

fn lerp(from: f32, to: f32, by: f32) -> f32 {
    from + (to - from) * by
}

impl Clip {
    fn new(animation: &Animation, model: &Model) -> Self {
        let whole = (0.0, animation.duration);
        let (start, end) = animation.work_area.unwrap_or(whole);
        let length = end - start;
        let moves = animation.curves.iter().map(|curve| {
            let at = match curve.target {
                CurveTarget::Parameter => param_at(model, &curve.id),
                CurveTarget::PartOpacity => model.parts.iter().position(|p| p.id == curve.id),
                CurveTarget::Model => None,
            };
            at.map(|at| (curve.target, at))
        });
        let baked = animation.physics_baked.iter();
        Self {
            start: if start.is_finite() { start } else { 0.0 },
            length: if length.is_finite() {
                length.max(0.0)
            } else {
                0.0
            },
            moves: moves.collect(),
            baked: baked.filter_map(|id| param_at(model, id)).collect(),
            animation: animation.clone(),
        }
    }

    /// Move the pose towards the animation's at `at` seconds, all the way
    /// with a `weight` of 1.
    fn apply(&self, at: f32, weight: f32, values: &mut [f32], puppet: &mut Puppet) {
        for (curve, moves) in self.animation.curves.iter().zip(&self.moves) {
            let to = anim::sample(&self.animation, curve, self.start + at);
            match (moves, to) {
                (Some((CurveTarget::Parameter, n)), Some(to)) => {
                    values[*n] = lerp(values[*n], to, weight);
                }
                (Some((CurveTarget::PartOpacity, n)), Some(to)) => {
                    let from = puppet.part_user_opacity(*n);
                    puppet.set_part_opacity(*n, lerp(from, to, weight));
                }
                _ => {}
            }
        }
    }
}

impl Rig {
    pub fn caps(&self) -> AvatarCaps {
        let faces = SPRITE_EXPRESSIONS.into_iter();
        let faces = faces.filter(|name| self.faces.contains_key(name));
        AvatarCaps {
            expressions: std::iter::once("neutral")
                .chain(faces)
                .map(str::to_owned)
                .collect(),
            actions: self.actions.keys().cloned().collect(),
            poses: Vec::new(),
        }
    }

    /// The parameters we would move that the model does not have.
    pub fn missing(&self) -> &[&'static str] {
        &self.missing
    }

    pub fn puppet(&self) -> &Puppet {
        &self.puppet
    }

    /// The pictures on the meshes, which the rig itself has no use for.
    pub fn take_textures(&mut self) -> Vec<RgbaImage> {
        std::mem::take(&mut self.textures)
    }

    pub fn action_length(&self, name: &str) -> Option<Duration> {
        let clip = self.actions.get(name)?;
        Some(Duration::try_from_secs_f32(clip.length).unwrap_or(Duration::MAX))
    }

    /// Pose the puppet `dt` seconds later.
    pub fn step(&mut self, cues: &Cues, dt: f32) {
        let dt = if dt.is_finite() {
            dt.clamp(0.0, MAX_STEP)
        } else {
            0.0
        };
        let Self { puppet, values, .. } = self;
        values.clear();
        values.extend(puppet.model().parameters.iter().map(|p| p.default));
        for part in 0..puppet.model().parts.len() {
            puppet.set_part_opacity(part, 1.0);
        }

        let mut baked: Vec<usize> = Vec::new();
        if let Some(idle) = &self.idle {
            self.idle_at += dt;
            if self.idle_at >= idle.length {
                self.idle_at = (self.idle_at % idle.length).max(0.0);
            }
            idle.apply(self.idle_at, 1.0, values, puppet);
            baked.extend(&idle.baked);
        }
        if self.acting.is_none()
            && let Some(name) = &cues.action
            && self.actions.contains_key(name)
        {
            self.acting = Some((name.clone(), 0.0));
        }
        if let Some((name, at)) = &mut self.acting {
            *at += dt;
            let action = &self.actions[name];
            let left = action.length - *at;
            if left > 0.0 {
                let weight = (at.min(left) / FADE).min(1.0);
                action.apply(*at, weight, values, puppet);
                baked.extend(&action.baked);
            } else {
                self.acting = None;
            }
        }

        for (name, weight) in &cues.emotions {
            for (at, value, blend) in self.faces.get(name).into_iter().flatten() {
                let v = &mut values[*at];
                *v = match blend {
                    ExpressionBlend::Add => *v + value * weight,
                    ExpressionBlend::Multiply => *v * lerp(1.0, *value, *weight),
                    ExpressionBlend::Overwrite => lerp(*v, *value, *weight),
                };
            }
        }
        for eye in self.controls.eyes.into_iter().flatten() {
            values[eye] *= 1.0 - cues.blink;
        }
        let gaze = cues.gaze.to_array();
        for (at, (_, axis, far)) in self.controls.gaze.into_iter().zip(GAZE) {
            if let Some(at) = at {
                values[at] += gaze[axis] * far;
            }
        }
        if let Some(mouth) = self.controls.mouth {
            values[mouth] = values[mouth].max(cues.mouth);
        }

        for (at, value) in values.iter().enumerate() {
            let p = &puppet.model().parameters[at];
            let value = match (value.is_finite(), p.repeat) {
                (false, _) => p.default,
                // The runtime wraps it.
                (true, true) => *value,
                (true, false) => value.clamp(p.min, p.max),
            };
            puppet.set_value(at, value);
        }
        puppet.hold_physics_params(&baked);
        puppet.step_physics(dt);
        puppet.update();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::puppet::fixture::*;
    use ayatsuri_format::model::{PhysicsGroup, PhysicsInput, PhysicsIo};
    use ayatsuri_format::model::{PhysicsNode, PhysicsOutput, PhysicsRange, PhysicsRig};
    use ayatsuri_format::payload::ExpressionBlend::{Add, Multiply, Overwrite};
    use ayatsuri_format::payload::{AomPayload, CurveTarget};
    use bevy::math::Vec2;

    fn load_with(payload: &AomPayload, config: &str) -> Result<Rig, String> {
        let config = toml::from_str(&format!("model = \"a.aom\"\n{config}")).unwrap();
        load(&aom(payload), &config)
    }

    fn rig(payload: &AomPayload) -> Rig {
        load_with(payload, "").unwrap()
    }

    fn value(rig: &Rig, id: &str) -> f32 {
        let model = rig.puppet().model();
        let at = model.parameters.iter().position(|p| p.id == id).unwrap();
        rig.puppet().value(at)
    }

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    fn happy(weight: f32) -> Cues {
        Cues {
            emotions: [("happy", weight)].into(),
            ..Cues::default()
        }
    }

    fn act(name: &str) -> Cues {
        Cues {
            action: Some(name.into()),
            ..Cues::default()
        }
    }

    #[test]
    fn blink_closes_both_eyes() {
        let mut rig = rig(&face());
        let blink = |blink| Cues {
            blink,
            ..Cues::default()
        };
        rig.step(&blink(1.0), 0.03);
        assert_eq!(value(&rig, "ParamEyeLOpen"), 0.0);
        assert_eq!(value(&rig, "ParamEyeROpen"), 0.0);
        rig.step(&blink(0.0), 0.03);
        assert_eq!(value(&rig, "ParamEyeLOpen"), 1.0);
        // The puppet itself has moved.
        let eye = |rig: &Rig| rig.puppet().mesh_geometry(1).unwrap().positions[1];
        assert!(near(eye(&rig), -0.19));
        rig.step(&blink(1.0), 0.03);
        assert!(near(eye(&rig), -0.104));
    }

    #[test]
    fn blink_multiplies_the_expression() {
        let mut face = face();
        let eyes = ["ParamEyeLOpen", "ParamEyeROpen"].map(|id| (id, 0.4, Overwrite));
        face.expressions = vec![expression("happy", &eyes)];
        let mut rig = rig(&face);
        rig.step(
            &Cues {
                blink: 0.5,
                ..happy(1.0)
            },
            0.03,
        );
        assert!(near(value(&rig, "ParamEyeLOpen"), 0.2));
    }

    #[test]
    fn the_mouth_opens() {
        let mut face = face();
        face.expressions = vec![expression("happy", &[("ParamMouthOpenY", 0.5, Add)])];
        let mut rig = rig(&face);
        let speak = |mouth, cues| Cues { mouth, ..cues };
        rig.step(&speak(0.7, Cues::default()), 0.03);
        assert!(near(value(&rig, "ParamMouthOpenY"), 0.7));
        // A smile with an open mouth stays open between words.
        rig.step(&speak(0.0, happy(1.0)), 0.03);
        assert!(near(value(&rig, "ParamMouthOpenY"), 0.5));
    }

    #[test]
    fn gaze_moves_eyes_and_a_little_of_the_head() {
        let mut rig = rig(&face());
        let look = |x, y| Cues {
            gaze: Vec2::new(x, y),
            ..Cues::default()
        };
        rig.step(&look(1.0, -0.5), 0.03);
        assert_eq!(value(&rig, "ParamEyeBallX"), 1.0);
        assert_eq!(value(&rig, "ParamAngleX"), 10.0);
        assert_eq!(value(&rig, "ParamEyeBallY"), -0.5);
        assert_eq!(value(&rig, "ParamAngleY"), -5.0);
    }

    #[test]
    fn a_param_target_respects_its_range() {
        let mut face = face();
        face.model.parameters[3].max = 0.4;
        face.expressions = vec![expression("happy", &[("ParamArm", 99.0, Add)])];
        let mut rig = rig(&face);
        rig.step(
            &Cues {
                gaze: Vec2::X,
                ..happy(1.0)
            },
            0.03,
        );
        assert_eq!(value(&rig, "ParamEyeBallX"), 0.4);
        assert_eq!(value(&rig, "ParamArm"), 10.0);
    }

    #[test]
    fn a_rig_without_eye_params_loads_and_says_so() {
        let mut face = face();
        face.model.parameters[0].id = "Param1".into();
        face.model.parameters[1].id = "Param2".into();
        let mut rig = rig(&face);
        assert_eq!(rig.missing(), ["ParamEyeLOpen", "ParamEyeROpen"]);
        rig.step(
            &Cues {
                blink: 1.0,
                ..Cues::default()
            },
            0.03,
        );
        assert_eq!(value(&rig, "Param1"), 1.0);
    }

    #[test]
    fn expressions_come_from_the_config_then_by_name() {
        let mut face = face();
        face.expressions = vec![
            expression("smile", &[("ParamArm", 1.0, Overwrite)]),
            expression("happy", &[("ParamArm", 2.0, Overwrite)]),
            expression("Sad", &[("ParamArm", 3.0, Overwrite)]),
        ];
        let mut rig = load_with(&face, "[expressions]\nhappy = \"smile\"\n").unwrap();
        assert_eq!(rig.caps().expressions, ["neutral", "happy", "sad"]);
        rig.step(&happy(1.0), 0.03);
        assert_eq!(value(&rig, "ParamArm"), 1.0);
        let err = load_with(&face, "[expressions]\nangry = \"rage\"\n")
            .err()
            .unwrap();
        assert!(
            err.contains("puppet.expressions.angry") && err.contains("rage"),
            "{err}"
        );
    }

    #[test]
    fn a_custom_expression_is_not_declared() {
        let mut face = face();
        face.expressions = vec![expression("smug", &[])];
        assert_eq!(rig(&face).caps().expressions, ["neutral"]);
    }

    #[test]
    fn an_expression_adds_multiplies_or_overwrites() {
        let mut face = face();
        face.model.parameters[7].default = 4.0;
        for (blend, by, whole, half) in [
            (Add, 2.0, 6.0, 5.0),
            (Multiply, 0.5, 2.0, 3.0),
            (Overwrite, 8.0, 8.0, 6.0),
        ] {
            face.expressions = vec![expression("happy", &[("ParamArm", by, blend)])];
            let mut rig = rig(&face);
            rig.step(&happy(1.0), 0.03);
            assert!(near(value(&rig, "ParamArm"), whole), "{blend:?}");
            rig.step(&happy(0.5), 0.03);
            assert!(near(value(&rig, "ParamArm"), half), "{blend:?}");
        }
    }

    #[test]
    fn idle_loops_and_an_action_returns_to_it() {
        let mut face = face();
        face.animations = vec![
            animation("breathe", 1.0, "ParamAngleX", 0.0, 10.0),
            animation("wave it", 2.0, "ParamArm", 5.0, 5.0),
        ];
        let config = "idle = \"breathe\"\n[actions]\nwave = \"wave it\"\n";
        let mut rig = load_with(&face, config).unwrap();
        assert_eq!(rig.caps().actions, ["wave"]);
        assert_eq!(rig.action_length("wave"), Some(Duration::from_secs(2)));
        let mut seen = Vec::new();
        for _ in 0..45 {
            rig.step(&Cues::default(), 0.05);
            seen.push(value(&rig, "ParamAngleX"));
        }
        // Twice round.
        let turns = seen.windows(2).filter(|w| w[1] < w[0]).count();
        assert_eq!(turns, 2, "{seen:?}");
        assert!(seen.iter().all(|x| (0.0..=10.0).contains(x)));

        rig.step(&act("wave"), 0.05);
        assert!(value(&rig, "ParamArm") < 2.0, "it fades in");
        for n in 0..20 {
            // Another one meanwhile is ignored.
            let cues = if n == 10 {
                act("wave")
            } else {
                Cues::default()
            };
            rig.step(&cues, 0.05);
        }
        assert_eq!(value(&rig, "ParamArm"), 5.0);
        for _ in 0..21 {
            rig.step(&Cues::default(), 0.05);
        }
        assert_eq!(value(&rig, "ParamArm"), 0.0);
        rig.step(&act("wave"), 0.05);
        rig.step(&Cues::default(), 0.05);
        assert!(value(&rig, "ParamArm") > 0.0, "it plays again");
    }

    #[test]
    fn a_long_pause_is_not_made_up_for() {
        let mut face = face();
        face.animations = vec![animation("a", 1.0, "ParamArm", 0.0, 10.0)];
        let mut rig = load_with(&face, "idle = \"a\"").unwrap();
        rig.step(&Cues::default(), 3600.0);
        assert!(near(value(&rig, "ParamArm"), 1.0));
        rig.step(&Cues::default(), f32::NAN);
        assert!(value(&rig, "ParamArm").is_finite());
    }

    #[test]
    fn an_animation_of_no_length_holds_still() {
        let mut face = face();
        for seconds in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let mut pose = animation("a", 0.0, "ParamArm", 3.0, 3.0);
            pose.duration = seconds;
            face.animations = vec![pose];
            let mut rig = load_with(&face, "idle = \"a\"\n[actions]\nb = \"a\"").unwrap();
            for _ in 0..10 {
                rig.step(&act("b"), 0.05);
            }
            assert_eq!(value(&rig, "ParamArm"), 3.0, "{seconds}");
        }
    }

    #[test]
    fn an_animation_fades_a_part() {
        let mut face = face();
        face.model.parts.push(ayatsuri_format::model::Part {
            id: "Hat".into(),
            parent_part: None,
            visible: true,
            enabled: true,
            binding: Default::default(),
            draw_orders: vec![500.0],
            offscreen: None,
            blend_shapes: vec![],
        });
        let mut hide = animation("hide", 1.0, "Hat", 0.25, 0.25);
        hide.curves[0].target = CurveTarget::PartOpacity;
        face.animations = vec![hide];
        let mut rig = load_with(&face, "idle = \"hide\"").unwrap();
        rig.step(&Cues::default(), 0.05);
        assert_eq!(rig.puppet().part_user_opacity(0), 0.25);
    }

    #[test]
    fn an_action_naming_no_animation_is_an_error() {
        let err = load_with(&face(), "[actions]\nwave = \"hello\"\n")
            .err()
            .unwrap();
        assert!(
            err.contains("puppet.actions.wave") && err.contains("hello"),
            "{err}"
        );
        let err = load_with(&face(), "idle = \"hello\"\n").err().unwrap();
        assert!(
            err.contains("puppet.idle") && err.contains("hello"),
            "{err}"
        );
    }

    /// The hair hangs from the head's angle.
    #[test]
    fn physics_follows_the_gaze() {
        let mut face = face();
        let range = |max: f32| PhysicsRange {
            min: -max,
            default: 0.0,
            max,
        };
        let node = |y| PhysicsNode {
            x: 0.0,
            y,
            mobility: 0.9,
            delay: 1.0,
            acceleration: 1.0,
            radius: 10.0,
        };
        face.model
            .parameters
            .push(parameter("ParamHair", -1.0, 1.0, 0.0));
        face.model.physics = Some(PhysicsRig {
            fps: 60.0,
            gravity_x: 0.0,
            gravity_y: -1.0,
            wind_x: 0.0,
            wind_y: 0.0,
            groups: vec![PhysicsGroup {
                id: "G".into(),
                name: "hair".into(),
                inputs: vec![PhysicsInput {
                    param: "ParamAngleX".into(),
                    weight: 100.0,
                    kind: PhysicsIo::X,
                    reflect: false,
                }],
                outputs: vec![PhysicsOutput {
                    param: "ParamHair".into(),
                    vertex: 1,
                    scale: 1.0,
                    weight: 100.0,
                    kind: PhysicsIo::Angle,
                    reflect: false,
                }],
                nodes: vec![node(0.0), node(10.0)],
                norm_position: range(10.0),
                norm_angle: range(10.0),
            }],
        });
        let mut rig = rig(&face);
        rig.step(&Cues::default(), 0.03);
        let mut swung = 0f32;
        for _ in 0..10 {
            let gaze = Vec2::X;
            rig.step(
                &Cues {
                    gaze,
                    ..Cues::default()
                },
                0.03,
            );
            swung = swung.max(value(&rig, "ParamHair").abs());
        }
        assert!(swung > 0.05, "{swung}");
    }

    #[test]
    fn a_cut_file_is_an_error() {
        let bytes = aom(&face());
        let config = PuppetConfig::default();
        for len in [0, 5, 12, bytes.len() / 2, bytes.len() - 1] {
            assert!(load(&bytes[..len], &config).is_err(), "at {len}");
        }
    }

    #[test]
    fn a_texture_index_out_of_range_is_an_error() {
        let mut face = face();
        face.model.art_meshes[1].texture = 3;
        let err = load_with(&face, "").err().unwrap();
        assert!(err.contains("EyeL"), "{err}");
    }

    #[test]
    fn a_mesh_that_does_not_add_up_is_an_error() {
        let mut broken = face();
        broken.model.art_meshes[1].indices[2] = 4;
        assert!(load_with(&broken, "").err().unwrap().contains("EyeL"));
        let mut broken = face();
        broken.model.art_meshes[2].uvs.pop();
        assert!(load_with(&broken, "").err().unwrap().contains("EyeR"));
    }

    /// The runtime would panic on it, or ask for all the memory there is.
    #[test]
    fn a_model_the_runtime_chokes_on_is_an_error() {
        use ayatsuri_format::model::DrawGroup;
        let mut broken = face();
        broken.model.parameters[7].min = 20.0;
        assert!(load_with(&broken, "").err().unwrap().contains("ParamArm"));
        let mut broken = face();
        broken.model.draw_groups = vec![DrawGroup {
            total: 0,
            min_order: i32::MIN,
            max_order: i32::MAX,
            items: vec![],
        }];
        assert!(load_with(&broken, "").err().unwrap().contains("draw order"));
    }

    #[test]
    fn a_texture_over_16384_px_is_an_error() {
        let mut face = face();
        face.textures[1] = png(image::RgbaImage::new(16385, 1)).into();
        let err = load_with(&face, "").err().unwrap();
        assert!(err.contains("texture 1"), "{err}");
    }

    #[test]
    fn a_zero_size_canvas_is_an_error() {
        for (width, height, scale) in [(0.0, 9.0, 1.0), (9.0, f32::NAN, 1.0), (9.0, 9.0, 0.0)] {
            let mut face = face();
            face.model.canvas.width = width;
            face.model.canvas.height = height;
            face.model.canvas.pixels_per_unit = scale;
            let err = load_with(&face, "").err().unwrap();
            assert!(err.contains("canvas"), "{err}");
        }
    }
}
