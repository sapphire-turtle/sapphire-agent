//! Looking into a `.vrm` or `.vrma` before bevy loads it, to say what is
//! wrong with it in words, and to know what the model can do.

use std::f32::consts::FRAC_PI_2;

use bevy::math::Quat;
use serde_json::{Value, json};

const MAGIC: &[u8] = b"glTF";
const JSON: &[u8] = b"JSON";
const BIN: &[u8] = b"BIN\0";
/// How far the arms come down from a T-pose, in radians.
const ARMS_DOWN: f32 = FRAC_PI_2 * 70.0 / 90.0;

/// The JSON of a binary glTF that is all there.
pub fn json(glb: &[u8]) -> Result<Value, String> {
    let word = |at: usize| {
        glb.get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
            .ok_or("the file is cut short")
    };
    if glb.get(..4) != Some(MAGIC) {
        return Err("not a binary glTF file".into());
    }
    let (version, length, json) = (word(4)?, word(8)?, word(12)?);
    if version != 2 {
        return Err(format!("glTF version {version} is not supported"));
    }
    if length > glb.len() {
        return Err("the file is cut short".into());
    }
    if glb.get(16..20) != Some(JSON) {
        return Err("the file does not start with its JSON".into());
    }
    let json = glb[20..].get(..json).ok_or("the file is cut short")?;
    serde_json::from_slice(json).map_err(|e| format!("the file's JSON is broken: {e}"))
}

/// Whether bevy_vrm1 can load the model: VRM 1.0, and complete.
pub fn vrm_version(glb: &[u8]) -> Result<(), String> {
    let extensions = &json(glb)?["extensions"];
    if extensions["VRMC_vrm"].is_object() {
        Ok(())
    } else if extensions["VRM"].is_object() {
        Err("this is a VRM 0.x model; only VRM 1.0 is supported".into())
    } else {
        Err("this is not a VRM model".into())
    }
}

/// Whether the file is an animation for a VRM.
pub fn vrma_version(glb: &[u8]) -> Result<(), String> {
    let json = json(glb)?;
    if !json["extensions"]["VRMC_vrm_animation"].is_object() {
        return Err("this is not a VRMA animation".into());
    }
    match json["animations"].as_array() {
        Some(animations) if !animations.is_empty() => Ok(()),
        _ => Err("the file holds no animation".into()),
    }
}

/// The preset expressions that change something, sorted.
pub fn presets(json: &Value) -> Vec<String> {
    let changes = |expression: &Value| {
        [
            "morphTargetBinds",
            "materialColorBinds",
            "textureTransformBinds",
        ]
        .iter()
        .any(|binds| expression[binds].as_array().is_some_and(|b| !b.is_empty()))
    };
    let presets = json["extensions"]["VRMC_vrm"]["expressions"]["preset"].as_object();
    let mut names: Vec<String> = presets
        .into_iter()
        .flatten()
        .filter(|(_, expression)| changes(expression))
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    names
}

/// Pack a binary glTF.
fn write(json: &Value, bin: &[u8]) -> Vec<u8> {
    let mut json = json.to_string().into_bytes();
    json.resize(json.len().next_multiple_of(4), b' ');
    let mut chunks = Vec::new();
    for (kind, data) in [(JSON, json.as_slice()), (BIN, bin)] {
        if !data.is_empty() {
            chunks.extend((data.len() as u32).to_le_bytes());
            chunks.extend(kind);
            chunks.extend(data);
        }
    }
    let mut glb = MAGIC.to_vec();
    glb.extend(2u32.to_le_bytes());
    glb.extend((12 + chunks.len() as u32).to_le_bytes());
    glb.extend(chunks);
    glb
}

/// The bones the standing clip holds still, so that a finished action leaves
/// none of them where it was.
const BONES: [&str; 53] = [
    "spine",
    "chest",
    "upperChest",
    "neck",
    "head",
    "jaw",
    "leftUpperLeg",
    "leftLowerLeg",
    "leftFoot",
    "leftToes",
    "rightUpperLeg",
    "rightLowerLeg",
    "rightFoot",
    "rightToes",
    "leftShoulder",
    "leftUpperArm",
    "leftLowerArm",
    "leftHand",
    "rightShoulder",
    "rightUpperArm",
    "rightLowerArm",
    "rightHand",
    "leftThumbMetacarpal",
    "leftThumbProximal",
    "leftThumbDistal",
    "leftIndexProximal",
    "leftIndexIntermediate",
    "leftIndexDistal",
    "leftMiddleProximal",
    "leftMiddleIntermediate",
    "leftMiddleDistal",
    "leftRingProximal",
    "leftRingIntermediate",
    "leftRingDistal",
    "leftLittleProximal",
    "leftLittleIntermediate",
    "leftLittleDistal",
    "rightThumbMetacarpal",
    "rightThumbProximal",
    "rightThumbDistal",
    "rightIndexProximal",
    "rightIndexIntermediate",
    "rightIndexDistal",
    "rightMiddleProximal",
    "rightMiddleIntermediate",
    "rightMiddleDistal",
    "rightRingProximal",
    "rightRingIntermediate",
    "rightRingDistal",
    "rightLittleProximal",
    "rightLittleIntermediate",
    "rightLittleDistal",
    "hips",
];

/// A VRMA clip of standing still with the arms lowered, for a model without
/// an idle animation: a VRM's rest is a T-pose.
pub fn standing() -> Vec<u8> {
    arms(ARMS_DOWN)
}

/// A clip of a second, with the arms `down` this far from a T-pose.
pub fn arms(down: f32) -> Vec<u8> {
    // The model faces +Z, so its left arm points to +X.
    let left = Quat::from_rotation_z(-down);
    let mut bin: Vec<u8> = Vec::new();
    let mut accessors = Vec::new();
    let mut views = Vec::new();
    // Two keys each, a second apart.
    let mut add = |kind: &str, key: &[f32], keys: [&[f32]; 2]| {
        let offset = bin.len();
        for x in keys.concat() {
            bin.extend(x.to_le_bytes());
        }
        let mut accessor = json!({
            "bufferView": views.len(), "componentType": 5126, "count": 2, "type": kind,
        });
        if kind == "SCALAR" {
            accessor["min"] = json!(key);
            accessor["max"] = json!([1.0]);
        }
        views.push(json!({"buffer": 0, "byteOffset": offset, "byteLength": bin.len() - offset}));
        accessors.push(accessor);
        accessors.len() - 1
    };
    let time = add("SCALAR", &[0.0], [&[0.0], &[1.0]]);
    let mut turn = |to: Quat| {
        let to = to.to_array();
        add("VEC4", &to, [&to, &to])
    };
    let (still, left, right) = (turn(Quat::IDENTITY), turn(left), turn(left.inverse()));
    let hips = add("VEC3", &[], [&[0.0, 1.0, 0.0]; 2]);

    let samplers: Vec<Value> = [still, left, right, hips]
        .iter()
        .map(|output| json!({"input": time, "output": output}))
        .collect();
    let mut nodes = Vec::new();
    let mut bones = serde_json::Map::new();
    let mut channels = Vec::new();
    for (node, bone) in BONES.iter().enumerate() {
        let sampler = match *bone {
            "leftUpperArm" => 1,
            "rightUpperArm" => 2,
            _ => 0,
        };
        nodes.push(json!({"name": bone}));
        bones.insert(bone.to_string(), json!({"node": node}));
        channels.push(json!({"sampler": sampler, "target": {"node": node, "path": "rotation"}}));
    }
    let root = BONES.len() - 1;
    nodes[root]["translation"] = json!([0.0, 1.0, 0.0]);
    nodes[root]["children"] = (0..root).collect();
    channels.push(json!({"sampler": 3, "target": {"node": root, "path": "translation"}}));
    write(
        &json!({
            "asset": {"version": "2.0"},
            "extensionsUsed": ["VRMC_vrm_animation"],
            "extensions": {"VRMC_vrm_animation": {
                "specVersion": "1.0",
                "humanoid": {"humanBones": bones},
            }},
            "scene": 0,
            "scenes": [{"nodes": [root]}],
            "nodes": nodes,
            "animations": [{"channels": channels, "samplers": samplers}],
            "accessors": accessors,
            "bufferViews": views,
            "buffers": [{"byteLength": bin.len()}],
        }),
        &bin,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn vrm_0_is_refused() {
        let err = vrm_version(&write(&json!({"extensions": {"VRM": {}}}), &[])).unwrap_err();
        assert!(err.contains("VRM 0.x"), "{err}");
        let err = vrm_version(&write(&json!({"asset": {}}), &[])).unwrap_err();
        assert!(err.contains("not a VRM"), "{err}");
        let ok = json!({"extensions": {"VRMC_vrm": {"specVersion": "1.0"}}});
        assert_eq!(vrm_version(&write(&ok, &[])), Ok(()));
    }

    #[test]
    fn a_cut_glb_is_refused() {
        let ok = json!({"extensions": {"VRMC_vrm": {"specVersion": "1.0"}}});
        let glb = write(&ok, &[1, 2, 3, 4]);
        assert_eq!(vrm_version(&glb), Ok(()));
        for len in [0, 3, 12, 19, 40, glb.len() - 1] {
            assert!(vrm_version(&glb[..len]).is_err(), "at {len}");
        }
        assert!(vrm_version(b"<html>not a model at all</html>").is_err());
    }

    #[test]
    fn a_huge_chunk_length_is_refused() {
        let mut glb = write(&json!({}), &[]);
        glb[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(vrm_version(&glb).is_err());
    }

    #[test]
    fn presets_that_move_nothing_do_not_count() {
        let glb = write(
            &json!({"extensions": {"VRMC_vrm": {"expressions": {"preset": {
                "happy": {"morphTargetBinds": [{"node": 1, "index": 0, "weight": 1.0}]},
                "angry": {"materialColorBinds": [{}]},
                "blink": {"morphTargetBinds": []},
                "sad": {},
            }}}}}),
            &[],
        );
        assert_eq!(presets(&json(&glb).unwrap()), ["angry", "happy"]);
        assert!(presets(&json!({})).is_empty());
    }

    #[test]
    fn the_standing_clip_is_a_vrma() {
        let clip = standing();
        assert_eq!(vrma_version(&clip), Ok(()));
        let err = vrma_version(&write(&json!({"asset": {}}), &[])).unwrap_err();
        assert!(err.contains("not a VRMA"), "{err}");
    }
}
