//! Where the camera stands, and what part of a flat picture a view shows.

use bevy::camera::{OrthographicProjection, ScalingMode};
use bevy::math::{URect, UVec2, Vec2, Vec3};
use bevy::transform::components::Transform;

/// How much taller than the body the picture is.
const MARGIN: f32 = 1.1;
/// Half the width a body takes with its arms lowered, of its height.
const HALF_WIDTH: f32 = 0.27;
/// The least height a face view shows, of the head bone's height above the
/// floor.
const FACE_HEIGHT: f32 = 0.42;
/// How much of that is below the head bone: the neck and the shoulders.
const SHOULDERS: f32 = 0.44;
/// How far from the middle of a face view the head reaches at most.
const HEAD_REACH: f32 = 0.95;
/// How far up, and to the side or front, of the head bone something may be
/// and still have a face view make room for it, of the bone's height above
/// the floor.
const HEAD_LIMIT: Vec2 = Vec2::new(0.5, 0.8);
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

/// A camera before the head bone at `head`, showing the chest up. How big a
/// head is for its body differs by the model, so the camera stands back until
/// all of `points`, what the head bone carries, is in the picture.
pub fn face(head: Vec3, points: &[Vec3], aspect: f32, fov_y: f32) -> Transform {
    let scale = head.y.max(0.1);
    let slope = (fov_y / 2.0).tan();
    let shoulders = FACE_HEIGHT * SHOULDERS * scale;
    let limit = Vec3::new(HEAD_LIMIT.x, HEAD_LIMIT.y, HEAD_LIMIT.x) * scale;
    let distance = points
        .iter()
        .map(|point| *point - head)
        // Long hair may hang out of the picture.
        .filter(|point| point.is_finite() && point.y >= 0.0)
        .map(|point| {
            let point = point.clamp(-limit, limit);
            // What is nearer to the camera than the head bone looks bigger.
            let up =
                (point.y + shoulders + HEAD_REACH * slope * point.z) / (slope * (1.0 + HEAD_REACH));
            let side = point.x.abs() / (HEAD_REACH * slope * aspect) + point.z;
            up.max(side)
        })
        .fold(FACE_HEIGHT * scale / 2.0 / slope, f32::max);
    // The lower edge of the picture stays where it is.
    let at = head + Vec3::Y * (distance * slope - shoulders);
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
            // The crown of an adult's head.
            let crown = head + Vec3::Y * 0.15 * y;
            for points in [&[][..], &[crown]] {
                let camera = face(head, points, 4.0 / 3.0, FOV);
                let at = |up: f32| project(camera, 4.0 / 3.0, head + Vec3::Y * up * y).y;
                assert!(at(0.15) < 0.97 && at(0.15) > 0.5, "{}", at(0.15));
                assert!(at(-0.12) > -1.0, "{}", at(-0.12));
            }
        }
    }

    #[test]
    fn face_shows_all_of_a_big_head() {
        let head = Vec3::new(0.0, 0.75, 0.0);
        let crown = Vec3::new(0.0, 1.1, 0.0);
        let fringe = Vec3::new(0.05, 1.08, 0.2);
        let side = Vec3::new(-0.3, 0.9, 0.1);
        for aspect in [4.0 / 3.0, 0.5] {
            let camera = face(head, &[crown, fringe, side], aspect, FOV);
            let at = [crown, fringe, side].map(|point| project(camera, aspect, point).abs());
            let most = at.iter().map(|p| p.max_element()).fold(0.0, f32::max);
            // In the picture, which is no larger than that takes.
            assert!(most < 0.97 && most > 0.9, "{aspect}: {at:?}");
            // The shoulders stay.
            let bottom = project(camera, aspect, head - Vec3::Y * 0.12 * head.y).y;
            assert!(bottom > -1.0 && bottom < -0.5, "{aspect}: {bottom}");
        }
    }

    #[test]
    fn a_stray_part_does_not_send_the_face_camera_away() {
        let head = Vec3::new(0.0, 1.4, 0.0);
        let stray = [
            Vec3::new(0.0, 90.0, 0.0),
            Vec3::new(50.0, 1.5, 0.0),
            Vec3::new(0.0, 1.5, 70.0),
            Vec3::NAN,
        ];
        let camera = face(head, &stray, 4.0 / 3.0, FOV);
        assert!(camera.translation.is_finite());
        assert!(camera.translation.z < 5.0, "{camera:?}");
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
