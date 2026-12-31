//! Where the camera stands, and what part of a flat picture a view shows.

use bevy::camera::{OrthographicProjection, ScalingMode};
use bevy::math::{URect, UVec2, Vec3};
use bevy::transform::components::Transform;

/// How much taller than the body the picture is.
const MARGIN: f32 = 1.1;
/// Half the width a body takes with its arms lowered, of its height.
const HALF_WIDTH: f32 = 0.27;
/// The height a face view shows, of the head bone's height above the floor.
const FACE_HEIGHT: f32 = 0.42;
/// How much of the canvas's width the default face crop takes.
const FACE_WIDTH: f32 = 0.6;

/// A camera in front of a body of `height` standing at the origin and facing
/// +Z, with all of it in the picture.
pub fn full(height: f32, aspect: f32, fov_y: f32) -> Transform {
    let half = (height / 2.0).max(height * HALF_WIDTH / aspect) * MARGIN;
    let middle = Vec3::Y * (height / 2.0);
    let distance = half / (fov_y / 2.0).tan();
    Transform::from_translation(middle + Vec3::Z * distance).looking_at(middle, Vec3::Y)
}

/// A camera on the head bone at `head`, showing the chest up.
pub fn face(head: Vec3, fov_y: f32) -> Transform {
    let height = FACE_HEIGHT * head.y.max(0.1);
    let at = head + Vec3::Y * (height * 0.06);
    let distance = height / 2.0 / (fov_y / 2.0).tan();
    Transform::from_translation(at + Vec3::Z * distance).looking_at(at, Vec3::Y)
}

/// A camera on a flat canvas that lies around the origin, showing all of
/// `rect` (in canvas pixels, y down) as large as it fits.
pub fn flat(canvas: UVec2, rect: URect) -> (Transform, OrthographicProjection) {
    let at = rect.as_rect().center() - canvas.as_vec2() / 2.0;
    let size = rect.size().as_vec2();
    let projection = OrthographicProjection {
        scaling_mode: ScalingMode::AutoMin {
            min_width: size.x,
            min_height: size.y,
        },
        ..OrthographicProjection::default_2d()
    };
    (Transform::from_xyz(at.x, -at.y, 0.0), projection)
}

/// The part of a flat canvas a face view shows: the configured rect (x, y,
/// width, height) as far as it is on the canvas, else 4:3 at the top centre.
pub fn face_crop(canvas: UVec2, config: Option<[u32; 4]>) -> URect {
    let configured = config
        .map(|[x, y, w, h]| {
            URect {
                min: UVec2::new(x, y),
                max: UVec2::new(x.saturating_add(w), y.saturating_add(h)),
            }
            .intersect(URect::from_corners(UVec2::ZERO, canvas))
        })
        .filter(|rect| !rect.is_empty());
    configured.unwrap_or_else(|| {
        let width = (canvas.x as f32 * FACE_WIDTH).min(canvas.y as f32 * 4.0 / 3.0);
        let size = UVec2::new(width.round() as u32, (width * 0.75).round() as u32).max(UVec2::ONE);
        let left = (canvas.x - size.x.min(canvas.x)) / 2;
        URect::from_corners(UVec2::new(left, 0), UVec2::new(left + size.x, size.y))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::math::Vec2;

    const FOV: f32 = 0.65;

    /// Where a point lands on the picture, -1 to 1 on each axis.
    fn project(camera: Transform, aspect: f32, point: Vec3) -> Vec2 {
        let p = camera.to_matrix().inverse().transform_point3(point);
        assert!(p.z < 0.0, "behind the camera");
        let half = (FOV / 2.0).tan() * -p.z;
        Vec2::new(p.x / (half * aspect), p.y / half)
    }

    #[test]
    fn full_fits_a_body_with_margin() {
        for (height, aspect) in [(1.6, 600.0 / 900.0), (0.8, 1.5), (1.6, 0.25)] {
            let camera = full(height, aspect, FOV);
            let top = project(camera, aspect, Vec3::Y * height).y;
            let bottom = project(camera, aspect, Vec3::ZERO).y;
            assert!(top < 0.97 && bottom > -0.97, "{top} {bottom}");
            assert!((top + bottom).abs() < 0.05, "not centred: {top} {bottom}");
            // Lowered arms reach a quarter of the height to each side.
            let side = project(camera, aspect, Vec3::new(height / 4.0, height / 2.0, 0.0)).x;
            assert!(side < 0.97, "{side}");
        }
        // No smaller than needed.
        let camera = full(1.6, 600.0 / 900.0, FOV);
        assert!(project(camera, 600.0 / 900.0, Vec3::Y * 1.6).y > 0.85);
    }

    #[test]
    fn face_shows_the_head_and_the_shoulders() {
        for y in [1.33, 0.7] {
            let head = Vec3::new(0.0, y, -0.01);
            let camera = face(head, FOV);
            let at = |up: f32| project(camera, 4.0 / 3.0, head + Vec3::Y * up * y).y;
            // The crown is about 0.15 heights above the head bone.
            assert!(at(0.15) < 0.97 && at(0.15) > 0.5, "{}", at(0.15));
            assert!(at(-0.12) > -1.0, "{}", at(-0.12));
        }
    }

    #[test]
    fn a_flat_view_shows_the_whole_rect() {
        let canvas = UVec2::new(1000, 2000);
        let (camera, projection) = flat(canvas, URect::new(200, 0, 800, 450));
        // The canvas's middle is the origin, and y points up.
        assert_eq!(camera.translation.truncate(), Vec2::new(0.0, 775.0));
        assert!(matches!(
            projection.scaling_mode,
            ScalingMode::AutoMin {
                min_width: 600.0,
                min_height: 450.0
            }
        ));
    }

    #[test]
    fn the_default_face_crop_is_4_3_at_the_top_centre() {
        let canvas = UVec2::new(1000, 2000);
        assert_eq!(face_crop(canvas, None), URect::new(200, 0, 800, 450));
        // A canvas too low for that.
        let crop = face_crop(UVec2::new(1000, 300), None);
        assert_eq!(crop, URect::new(300, 0, 700, 300));
    }

    #[test]
    fn a_configured_crop_is_clamped_to_the_canvas() {
        let canvas = UVec2::new(1000, 2000);
        assert_eq!(
            face_crop(canvas, Some([100, 50, 400, 300])),
            URect::new(100, 50, 500, 350)
        );
        assert_eq!(
            face_crop(canvas, Some([900, 1900, u32::MAX, 300])),
            URect::new(900, 1900, 1000, 2000)
        );
        // Nothing left of it: the default.
        for outside in [[1000, 0, 10, 10], [0, 0, 0, 10]] {
            assert_eq!(face_crop(canvas, Some(outside)), face_crop(canvas, None));
        }
    }
}
