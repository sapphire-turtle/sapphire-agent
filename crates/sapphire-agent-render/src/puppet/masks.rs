//! Which meshes a mesh shows inside, or outside, of.

use ayatsuri_core::clip;
use ayatsuri_format::model::{Model, flags};

/// The clipping of a whole puppet.
#[derive(Debug, Default, PartialEq)]
pub struct MaskPlan {
    /// The distinct sets of meshes that clip others. A point is in a set
    /// when it is in any of its meshes.
    pub sets: Vec<Vec<u32>>,
    /// For each mesh the sets it shows inside of, or outside of when `true`.
    pub of_mesh: Vec<Vec<(usize, bool)>>,
}

impl MaskPlan {
    /// The number of a set, new or not.
    fn set(&mut self, mut meshes: Vec<u32>) -> usize {
        meshes.sort_unstable();
        meshes.dedup();
        let known = self.sets.iter().position(|set| *set == meshes);
        known.unwrap_or_else(|| {
            self.sets.push(meshes);
            self.sets.len() - 1
        })
    }
}

pub fn plan(model: &Model) -> MaskPlan {
    let mut plan = MaskPlan::default();
    for (at, mesh) in model.art_meshes.iter().enumerate() {
        let mut clips = Vec::new();
        // Its own masks, then those it inherits from them.
        for (level, set) in clip::chain_of(model, at).0.into_iter().enumerate() {
            let inverted = level == 0 && mesh.flags & flags::INVERTED_MASK != 0;
            clips.push((plan.set(set), inverted));
        }
        // Those of the offscreen parts around it.
        let mut around = mesh.parent_part;
        for _ in 0..model.parts.len() {
            let Some(part) = around.and_then(|part| model.parts.get(part as usize)) else {
                break;
            };
            if let Some(layer) = &part.offscreen {
                let there = |mask: &&u32| (**mask as usize) < model.art_meshes.len();
                let set: Vec<u32> = layer.masks.iter().filter(there).copied().collect();
                if !set.is_empty() {
                    clips.push((plan.set(set), layer.inverted));
                }
            }
            around = part.parent_part;
        }
        plan.of_mesh.push(clips);
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::puppet::fixture::{blank, mesh, quad};
    use ayatsuri_format::model::{Offscreen, Part};

    fn meshes(masks: &[&[u32]]) -> Model {
        let mut model = blank().model;
        for (n, masks) in masks.iter().enumerate() {
            let mut mesh = mesh(
                &format!("M{n}"),
                0,
                500.0,
                None,
                &[quad(0.0, 0.0, 1.0, 1.0)],
            );
            mesh.masks = masks.to_vec();
            model.art_meshes.push(mesh);
        }
        model
    }

    #[test]
    fn mask_sets_are_shared() {
        // The order of a set does not matter, nor does a mask that is not there.
        let plan = plan(&meshes(&[&[], &[], &[0, 1], &[1, 0, 1], &[1], &[99]]));
        assert_eq!(plan.sets, [vec![0, 1], vec![1]]);
        assert_eq!(
            plan.of_mesh,
            [
                vec![],
                vec![],
                vec![(0, false)],
                vec![(0, false)],
                vec![(1, false)],
                vec![],
            ]
        );
    }

    #[test]
    fn inherited_and_inverted_masks_are_planned() {
        // A highlight (2) in the iris (1) in the white of the eye (0).
        let mut model = meshes(&[&[], &[0], &[1], &[0]]);
        model.art_meshes[2].clip_inherit = true;
        model.art_meshes[3].flags |= flags::INVERTED_MASK;
        let plan = plan(&model);
        assert_eq!(plan.sets, [vec![0], vec![1]]);
        assert_eq!(plan.of_mesh[1], [(0, false)]);
        assert_eq!(plan.of_mesh[2], [(1, false), (0, false)]);
        assert_eq!(plan.of_mesh[3], [(0, true)]);
    }

    #[test]
    fn an_offscreen_part_clips_all_that_is_in_it() {
        let mut model = meshes(&[&[], &[]]);
        model.parts.push(Part {
            id: "P".into(),
            parent_part: None,
            visible: true,
            enabled: true,
            binding: Default::default(),
            draw_orders: vec![500.0],
            offscreen: Some(Offscreen {
                masks: vec![0],
                inverted: true,
                blend: Default::default(),
                opacities: vec![1.0],
            }),
            blend_shapes: vec![],
        });
        model.art_meshes[1].parent_part = Some(0);
        assert_eq!(plan(&model).of_mesh, [vec![], vec![(0, true)]]);
        // Even in a file whose parts go round in circles.
        model.parts[0].parent_part = Some(0);
        plan(&model);
    }
}
