//! Watching stereo (3D) and VR pictures as an ordinary flat video.
//!
//! A side-by-side file holds two pictures in one frame, one per eye, and a
//! VR file holds a sphere (or half of one) flattened into a rectangle. A
//! [`ViewMode`] says how a frame is laid out and what to show of it: one
//! eye's half, and for VR the part a virtual [`Camera`] sees.
//!
//! The mapping from a point on the screen to a point of the picture is
//! [`Rays`]. It exists twice, here in Rust for the CPU path
//! ([`project_bgra`]) and as [`HLSL_VIEW`] for GPU renderers; keep the two
//! in step.
//!
//! The set of projections and the camera controls follow mpv360
//! (<https://github.com/kasper93/mpv360>).

use std::f32::consts::{FRAC_PI_2, PI, TAU};

/// How a (one-eye) picture maps to the directions one looks in.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub enum Projection {
    /// An ordinary flat picture, shown as it is.
    #[default]
    Flat,
    /// The whole sphere, 360° x 180°.
    Equirectangular,
    /// The front half of the sphere, 180° x 180° ("VR180").
    HalfEquirectangular,
    /// A circular (equidistant) fisheye lens filling the picture. `fov` is
    /// the angle the circle covers in degrees, usually 180 to 200.
    Fisheye { fov: f32 },
}

/// How the pictures for the two eyes share a frame.
///
/// The `Half` layouts squeeze each eye's picture to half its width or
/// height, so that the frame keeps the shape of one picture; most 3D films
/// are made so. The difference only matters for [`Projection::Flat`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StereoLayout {
    /// One picture for both eyes.
    #[default]
    Mono,
    /// Left eye on the left; each half has its true shape.
    SideBySide,
    /// Left eye on the left, each squeezed to half its width.
    HalfSideBySide,
    /// Left eye on top; each half has its true shape.
    TopBottom,
    /// Left eye on top, each squeezed to half its height.
    HalfTopBottom,
}

/// The eye whose picture is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Eye {
    #[default]
    Left,
    Right,
}

/// Where a viewer inside a VR picture looks. Angles are in degrees.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    /// Turn to the right (negative: left).
    pub yaw: f32,
    /// Tilt up (negative: down), -90 to 90.
    pub pitch: f32,
    /// Turn of the camera around its axis, clockwise.
    pub roll: f32,
    /// Horizontal field of view; smaller zooms in.
    /// [`MIN_FOV`](Self::MIN_FOV) to [`MAX_FOV`](Self::MAX_FOV).
    pub fov: f32,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            yaw: 0.0,
            pitch: 0.0,
            roll: 0.0,
            fov: 90.0,
        }
    }
}

impl Camera {
    pub const MIN_FOV: f32 = 10.0;
    /// Beyond this a flat picture is stretched past recognition at its
    /// edges.
    pub const MAX_FOV: f32 = 150.0;

    /// The same camera with every angle in range: yaw and roll wrapped to
    /// -180..=180, pitch and field of view clamped, and values that are not
    /// numbers replaced by the defaults.
    pub fn normalized(self) -> Self {
        let or = |v: f32, default: f32| if v.is_finite() { v } else { default };
        let wrap = |v: f32| {
            let v = or(v, 0.0);
            if v.abs() <= 180.0 {
                v
            } else {
                (v + 180.0).rem_euclid(360.0) - 180.0
            }
        };
        Self {
            yaw: wrap(self.yaw),
            pitch: or(self.pitch, 0.0).clamp(-90.0, 90.0),
            roll: wrap(self.roll),
            fov: or(self.fov, Self::default().fov).clamp(Self::MIN_FOV, Self::MAX_FOV),
        }
    }

    /// Turned by `yaw` degrees to the right and `pitch` degrees up.
    pub fn turned(self, yaw: f32, pitch: f32) -> Self {
        Self {
            yaw: self.yaw + yaw,
            pitch: self.pitch + pitch,
            ..self
        }
        .normalized()
    }

    /// Turned as if the scene was dragged by (`dx`, `dy`) pixels (right and
    /// down) in a view `width` pixels wide: at the centre of the view the
    /// scene stays under the pointer at any zoom.
    pub fn dragged(self, dx: f32, dy: f32, width: f32) -> Self {
        if width.is_nan() || width <= 0.0 {
            return self.normalized();
        }
        let tan = (self.normalized().fov.to_radians() / 2.0).tan();
        let degrees_per_pixel = (2.0 * tan / width).to_degrees();
        self.turned(-dx * degrees_per_pixel, dy * degrees_per_pixel)
    }

    /// Zoomed: the field of view multiplied by `factor` (below 1 zooms in).
    pub fn zoomed(self, factor: f32) -> Self {
        Self {
            fov: self.normalized().fov * factor,
            ..self
        }
        .normalized()
    }
}

/// How a frame is laid out, and what of it to show. The default shows the
/// frame as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ViewMode {
    pub projection: Projection,
    pub layout: StereoLayout,
    /// Ignored for [`StereoLayout::Mono`].
    pub eye: Eye,
    /// Ignored for [`Projection::Flat`].
    pub camera: Camera,
}

impl ViewMode {
    /// A mode showing the left eye, looking straight ahead.
    pub fn new(projection: Projection, layout: StereoLayout) -> Self {
        Self {
            projection,
            layout,
            ..Self::default()
        }
    }

    /// Whether the frame is shown as it is.
    pub fn is_plain(&self) -> bool {
        !self.is_projected() && self.layout == StereoLayout::Mono
    }

    /// Whether a camera looks into the picture (every projection but
    /// [`Flat`](Projection::Flat)). Such a view has no shape of its own: it
    /// fills whatever it is drawn into.
    pub fn is_projected(&self) -> bool {
        self.projection != Projection::Flat
    }

    /// How many pictures the frame holds next to each other and on top of
    /// each other.
    fn grid(&self) -> (u32, u32) {
        match self.layout {
            StereoLayout::Mono => (1, 1),
            StereoLayout::SideBySide | StereoLayout::HalfSideBySide => (2, 1),
            StereoLayout::TopBottom | StereoLayout::HalfTopBottom => (1, 2),
        }
    }

    /// The shown eye's part of an upright picture of `size` pixels: left,
    /// top, width, height. At least one pixel for a picture that has any.
    pub fn eye_rect(&self, size: (u32, u32)) -> (u32, u32, u32, u32) {
        let (columns, rows) = self.grid();
        let (w, h) = (
            (size.0 / columns).max(size.0.min(1)),
            (size.1 / rows).max(size.1.min(1)),
        );
        match self.eye {
            Eye::Left => (0, 0, w, h),
            Eye::Right => (size.0 - w, size.1 - h, w, h),
        }
    }

    /// Width / height of the shown eye's picture, from that of the whole
    /// upright picture as displayed.
    pub fn eye_aspect(&self, whole: f64) -> f64 {
        match self.layout {
            StereoLayout::SideBySide => whole / 2.0,
            StereoLayout::TopBottom => whole * 2.0,
            StereoLayout::Mono | StereoLayout::HalfSideBySide | StereoLayout::HalfTopBottom => {
                whole
            }
        }
    }

    /// The mapping for a view of `aspect` (width / height); `None` for a
    /// flat picture, which needs none.
    pub fn rays(&self, aspect: f32) -> Option<Rays> {
        let (kind, half_fov) = match self.projection {
            Projection::Flat => return None,
            Projection::Equirectangular => (RayKind::Equirectangular, 0.0),
            Projection::HalfEquirectangular => (RayKind::HalfEquirectangular, 0.0),
            Projection::Fisheye { fov } => {
                let fov = if fov.is_finite() { fov } else { 180.0 };
                (RayKind::Fisheye, fov.clamp(1.0, 360.0).to_radians() / 2.0)
            }
        };
        let camera = self.camera.normalized();
        let (sy, cy) = camera.yaw.to_radians().sin_cos();
        let (sp, cp) = camera.pitch.to_radians().sin_cos();
        let (sr, cr) = camera.roll.to_radians().sin_cos();
        let tan = (camera.fov.to_radians() / 2.0).tan();
        let aspect = if aspect.is_finite() && aspect > 0.0 {
            aspect
        } else {
            1.0
        };
        Some(Rays {
            // Yaw * pitch * roll, with x right, y down and z ahead.
            rows: [
                [cy * cr + sy * sp * sr, -cy * sr + sy * sp * cr, sy * cp],
                [cp * sr, cp * cr, -sp],
                [-sy * cr + cy * sp * sr, sy * sr + cy * sp * cr, cy * cp],
            ],
            scale: [tan, tan / aspect],
            kind,
            half_fov,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RayKind {
    Equirectangular,
    HalfEquirectangular,
    Fisheye,
}

/// Where the points of a projected view come from in the eye's picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rays {
    /// View to world rotation.
    rows: [[f32; 3]; 3],
    /// Tangents of half the horizontal and vertical field of view.
    scale: [f32; 2],
    kind: RayKind,
    /// Half the angle of a fisheye picture, radians.
    half_fov: f32,
}

impl Rays {
    /// The point of the picture (0..1 from its left and top edge) seen at
    /// (`x`, `y`) of the view, -1..1 from left to right and top to bottom;
    /// `None` where the picture shows nothing.
    pub fn source(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        let ray = [x * self.scale[0], y * self.scale[1], 1.0];
        let length = (ray[0] * ray[0] + ray[1] * ray[1] + 1.0).sqrt();
        let [dx, dy, dz] = self
            .rows
            .map(|r| (r[0] * ray[0] + r[1] * ray[1] + r[2] * ray[2]) / length);
        let longitude = dx.atan2(dz);
        let latitude = dy.clamp(-1.0, 1.0).asin();
        match self.kind {
            RayKind::Equirectangular => Some((longitude / TAU + 0.5, latitude / PI + 0.5)),
            RayKind::HalfEquirectangular => {
                (longitude.abs() <= FRAC_PI_2).then(|| (longitude / PI + 0.5, latitude / PI + 0.5))
            }
            RayKind::Fisheye => {
                let r = dz.clamp(-1.0, 1.0).acos() / self.half_fov;
                let side = (dx * dx + dy * dy).sqrt().max(1e-6);
                (r <= 1.0).then(|| (0.5 + 0.5 * r * dx / side, 0.5 + 0.5 * r * dy / side))
            }
        }
    }

    /// Whether the picture's left and right edges meet.
    pub fn wraps(&self) -> bool {
        self.kind == RayKind::Equirectangular
    }

    /// The `cbuffer` contents [`HLSL_VIEW`] expects.
    pub fn to_array(&self) -> [f32; 16] {
        let [a, b, c] = self.rows;
        let kind = match self.kind {
            RayKind::Equirectangular => 0.0,
            RayKind::HalfEquirectangular => 1.0,
            RayKind::Fisheye => 2.0,
        };
        [
            a[0],
            a[1],
            a[2],
            0.0,
            b[0],
            b[1],
            b[2],
            0.0,
            c[0],
            c[1],
            c[2],
            0.0,
            self.scale[0],
            self.scale[1],
            kind,
            self.half_fov,
        ]
    }

    /// The angles the whole picture covers, radians.
    fn span(&self) -> (f32, f32) {
        match self.kind {
            RayKind::Equirectangular => (TAU, PI),
            RayKind::HalfEquirectangular => (PI, PI),
            RayKind::Fisheye => (2.0 * self.half_fov, 2.0 * self.half_fov),
        }
    }

    /// The size at which an eye's picture has about one pixel per pixel of
    /// a `width` pixels wide view (at its centre), at most `native`. A
    /// larger one costs time and, without filtering, aliases.
    pub fn picture_size(&self, width: u32, native: (u32, u32)) -> (u32, u32) {
        let per_radian = width as f32 / 2.0 / self.scale[0];
        let (h, v) = self.span();
        let size = |span: f32, native: u32| {
            ((span * per_radian).ceil() as u32).clamp(native.min(1), native)
        };
        (size(h, native.0), size(v, native.1))
    }
}

/// HLSL: `view_source(at, p0, p1, p2, p3, visible)` is [`Rays::source`],
/// with `at` in -1..1 and the four vectors of [`Rays::to_array`]; `visible`
/// is false where the picture shows nothing.
pub const HLSL_VIEW: &str = r"
static const float PI = 3.14159265;

float2 view_source(float2 at, float4 p0, float4 p1, float4 p2, float4 p3, out bool visible) {
    float3 ray = normalize(float3(at * p3.xy, 1.0));
    float3 dir = float3(dot(p0.xyz, ray), dot(p1.xyz, ray), dot(p2.xyz, ray));
    // atan2(0, 0) is undefined in HLSL: straight up and down.
    float longitude = abs(dir.x) + abs(dir.z) < 1e-6 ? 0.0 : atan2(dir.x, dir.z);
    float latitude = asin(clamp(dir.y, -1.0, 1.0));
    if (p3.z > 1.5) {
        float r = acos(clamp(dir.z, -1.0, 1.0)) / p3.w;
        visible = r <= 1.0;
        return 0.5 + 0.5 * r * dir.xy / max(length(dir.xy), 1e-6);
    }
    if (p3.z > 0.5) {
        visible = abs(longitude) <= PI / 2.0;
        return float2(longitude / PI, latitude / PI) + 0.5;
    }
    visible = true;
    return float2(longitude / (2.0 * PI), latitude / PI) + 0.5;
}
";

/// Draws the view `rays` describe of an eye's `picture` (`size` pixels of
/// BGRA) as `out` pixels of opaque BGRA, black where there is no picture.
/// Samples bilinearly; [`Rays::picture_size`] is the size to pass.
///
/// Errors if `picture` is not exactly `size` pixels, or either size is zero.
pub fn project_bgra(
    rays: &Rays,
    picture: &[u8],
    size: (u32, u32),
    out: (u32, u32),
) -> Result<Vec<u8>, String> {
    let (w, h) = (size.0 as usize, size.1 as usize);
    if w == 0 || h == 0 || out.0 == 0 || out.1 == 0 {
        return Err("empty picture or view".into());
    }
    if w.checked_mul(h).and_then(|n| n.checked_mul(4)) != Some(picture.len()) {
        return Err(format!(
            "{} bytes are not {w}x{h} BGRA pixels",
            picture.len()
        ));
    }
    let (pixels, _) = picture.as_chunks::<4>();
    let column = |x: i64| {
        if rays.wraps() {
            x.rem_euclid(w as i64) as usize
        } else {
            x.clamp(0, w as i64 - 1) as usize
        }
    };
    let row = |y: i64| y.clamp(0, h as i64 - 1) as usize;
    let mut result = Vec::with_capacity(out.0 as usize * out.1 as usize * 4);
    for y in 0..out.1 {
        let vy = (y as f32 + 0.5) / out.1 as f32 * 2.0 - 1.0;
        for x in 0..out.0 {
            let vx = (x as f32 + 0.5) / out.0 as f32 * 2.0 - 1.0;
            let Some((u, v)) = rays.source(vx, vy) else {
                result.extend_from_slice(&[0, 0, 0, 255]);
                continue;
            };
            let (px, py) = (u * w as f32 - 0.5, v * h as f32 - 0.5);
            let (left, top) = (px.floor(), py.floor());
            let (fx, fy) = (px - left, py - top);
            let (left, top) = (left as i64, top as i64);
            let at = |dx: i64, dy: i64| pixels[row(top + dy) * w + column(left + dx)];
            let (a, b, c, d) = (at(0, 0), at(1, 0), at(0, 1), at(1, 1));
            for i in 0..3 {
                let mix = |p: u8, q: u8, f: f32| f32::from(p) * (1.0 - f) + f32::from(q) * f;
                let value = mix(a[i], b[i], fx) * (1.0 - fy) + mix(c[i], d[i], fx) * fy;
                result.push(value.round() as u8);
            }
            result.push(255);
        }
    }
    Ok(result)
}

/// Cuts the shown eye's part out of an upright BGRA picture of `size`
/// pixels; the result is as large as [`ViewMode::eye_rect`] says.
///
/// Errors if `picture` is not exactly `size` pixels.
pub fn crop_eye(view: &ViewMode, picture: Vec<u8>, size: (u32, u32)) -> Result<Vec<u8>, String> {
    let row = size.0 as usize * 4;
    if row.checked_mul(size.1 as usize) != Some(picture.len()) {
        return Err(format!(
            "{} bytes are not {}x{} BGRA pixels",
            picture.len(),
            size.0,
            size.1
        ));
    }
    if view.layout == StereoLayout::Mono || picture.is_empty() {
        return Ok(picture);
    }
    let (left, top, w, h) = view.eye_rect(size);
    let (left, w) = (left as usize * 4, w as usize * 4);
    Ok(picture
        .chunks_exact(row)
        .skip(top as usize)
        .take(h as usize)
        .flat_map(|r| &r[left..left + w])
        .copied()
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vr180(camera: Camera) -> ViewMode {
        ViewMode {
            camera,
            ..ViewMode::new(Projection::HalfEquirectangular, StereoLayout::SideBySide)
        }
    }

    fn source(view: ViewMode, x: f32, y: f32) -> Option<(f32, f32)> {
        view.rays(1.0).and_then(|r| r.source(x, y))
    }

    #[track_caller]
    fn assert_near(got: Option<(f32, f32)>, want: (f32, f32)) {
        assert!(
            got.is_some_and(|g| (g.0 - want.0).abs() < 1e-4 && (g.1 - want.1).abs() < 1e-4),
            "{got:?}, expected {want:?}"
        );
    }

    #[test]
    fn eyes_and_shapes() {
        let mut v = ViewMode::new(Projection::Flat, StereoLayout::SideBySide);
        assert_eq!(v.eye_rect((3840, 1080)), (0, 0, 1920, 1080));
        v.eye = Eye::Right;
        assert_eq!(v.eye_rect((3840, 1080)), (1920, 0, 1920, 1080));
        // An odd width leaves the middle column to neither eye.
        assert_eq!(v.eye_rect((5, 4)), (3, 0, 2, 4));
        assert_eq!(v.eye_rect((1, 4)), (0, 0, 1, 4));
        assert!((v.eye_aspect(32.0 / 9.0) - 16.0 / 9.0).abs() < 1e-9);
        v.layout = StereoLayout::HalfSideBySide;
        assert!((v.eye_aspect(16.0 / 9.0) - 16.0 / 9.0).abs() < 1e-9);
        v.layout = StereoLayout::TopBottom;
        assert_eq!(v.eye_rect((1920, 2160)), (0, 1080, 1920, 1080));
        assert!((v.eye_aspect(8.0 / 9.0) - 16.0 / 9.0).abs() < 1e-9);
        assert!(ViewMode::default().is_plain());
        assert!(!v.is_plain());
        assert!(v.rays(1.0).is_none());
    }

    #[test]
    fn straight_ahead_is_the_centre() {
        for projection in [
            Projection::Equirectangular,
            Projection::HalfEquirectangular,
            Projection::Fisheye { fov: 190.0 },
        ] {
            let v = ViewMode::new(projection, StereoLayout::Mono);
            assert_near(source(v, 0.0, 0.0), (0.5, 0.5));
        }
    }

    #[test]
    fn camera_directions() {
        // 45° right and up in a 180° picture are a quarter of it.
        let right = vr180(Camera::default().turned(45.0, 0.0));
        assert_near(source(right, 0.0, 0.0), (0.75, 0.5));
        let up = vr180(Camera::default().turned(0.0, 45.0));
        assert_near(source(up, 0.0, 0.0), (0.5, 0.25));
        // The view's right edge is half the field of view (90°) away.
        assert_near(source(vr180(Camera::default()), 1.0, 0.0), (0.75, 0.5));
        assert_near(source(vr180(Camera::default()), 0.0, 1.0), (0.5, 0.75));
        // The camera turned a quarter clockwise: its right is down.
        let rolled = vr180(Camera {
            roll: 90.0,
            ..Camera::default()
        });
        assert_near(source(rolled, 1.0, 0.0), (0.5, 0.75));
        // In a 360° picture the same turn is an eighth.
        let whole = ViewMode {
            projection: Projection::Equirectangular,
            ..right
        };
        assert_near(source(whole, 0.0, 0.0), (0.625, 0.5));
        // A fisheye's radius is proportional to the angle.
        let fisheye = ViewMode {
            projection: Projection::Fisheye { fov: 180.0 },
            ..right
        };
        assert_near(source(fisheye, 0.0, 0.0), (0.75, 0.5));
    }

    #[test]
    fn nothing_behind_half_a_sphere() {
        let behind = Camera::default().turned(180.0, 0.0);
        assert_eq!(source(vr180(behind), 0.0, 0.0), None);
        let fisheye = ViewMode {
            projection: Projection::Fisheye { fov: 180.0 },
            ..vr180(behind)
        };
        assert_eq!(source(fisheye, 0.0, 0.0), None);
        let whole = ViewMode {
            projection: Projection::Equirectangular,
            ..vr180(behind)
        };
        assert!(source(whole, 0.1, 0.0).is_some());
    }

    #[test]
    fn camera_stays_in_range() {
        let c = Camera::default().turned(190.0, 100.0);
        assert!((c.yaw + 170.0).abs() < 1e-3 && c.pitch == 90.0, "{c:?}");
        let c = Camera {
            yaw: f32::NAN,
            pitch: f32::INFINITY,
            roll: 720.0,
            fov: 0.0,
        }
        .normalized();
        assert_eq!((c.yaw, c.pitch, c.roll, c.fov), (0.0, 0.0, 0.0, 10.0));
        assert_eq!(Camera::default().zoomed(100.0).fov, Camera::MAX_FOV);
        assert_eq!(Camera::default().zoomed(0.5).fov, 45.0);
    }

    #[test]
    fn dragging_keeps_the_scene_under_the_pointer() {
        // One pixel at the centre of a 90° view 1000 pixels wide.
        let moved = Camera::default().dragged(1.0, 0.0, 1000.0);
        let before = source(vr180(Camera::default()), 0.0, 0.0);
        let after = source(vr180(moved), 0.002, 0.0);
        assert!(moved.yaw < 0.0);
        if let (Some(b), Some(a)) = (before, after) {
            assert!((a.0 - b.0).abs() < 1e-5, "{b:?} {a:?}");
        } else {
            panic!("{before:?} {after:?}");
        }
        // Dragging down looks up; without a size nothing moves.
        assert!(Camera::default().dragged(0.0, 5.0, 100.0).pitch > 0.0);
        assert_eq!(Camera::default().dragged(5.0, 5.0, 0.0), Camera::default());
    }

    #[test]
    fn projects_pixels() {
        // Left half blue, right half red; looking 45° right sees red only,
        // looking behind sees black.
        let picture: Vec<u8> = (0..64 * 64)
            .flat_map(|i| {
                if i % 64 < 32 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                }
            })
            .collect();
        let draw = |yaw: f32| {
            let Some(rays) = vr180(Camera::default().turned(yaw, 0.0)).rays(1.0) else {
                panic!("no rays");
            };
            project_bgra(&rays, &picture, (64, 64), (9, 9)).unwrap_or_else(|e| panic!("{e}"))
        };
        let centre = 4 * (4 * 9 + 4);
        assert_eq!(draw(45.0)[centre..centre + 4], [0, 0, 255, 255]);
        assert_eq!(draw(-45.0)[centre..centre + 4], [255, 0, 0, 255]);
        assert_eq!(draw(180.0)[centre..centre + 4], [0, 0, 0, 255]);
        assert_eq!(draw(0.0).len(), 9 * 9 * 4);
        let Some(rays) = vr180(Camera::default()).rays(1.0) else {
            panic!("no rays");
        };
        assert!(project_bgra(&rays, &picture, (64, 63), (9, 9)).is_err());
        assert!(project_bgra(&rays, &[], (0, 0), (9, 9)).is_err());
    }

    #[test]
    fn picture_size_follows_the_zoom() {
        let size = |fov, width| {
            let camera = Camera {
                fov,
                ..Camera::default()
            };
            vr180(camera)
                .rays(1.0)
                .map(|r| r.picture_size(width, (4096, 4096)))
        };
        // 90° over 1000 pixels: 500 pixels per radian, π radians.
        assert_eq!(size(90.0, 1000), Some((1571, 1571)));
        assert_eq!(size(20.0, 1000), Some((4096, 4096)));
    }

    #[test]
    fn crops_an_eye() {
        let picture: Vec<u8> = (0..4u8).flat_map(|i| [i; 4]).collect();
        let mut v = ViewMode::new(Projection::Flat, StereoLayout::HalfSideBySide);
        v.eye = Eye::Right;
        let crop = |v: &ViewMode, size| crop_eye(v, picture.clone(), size);
        assert_eq!(crop(&v, (2, 2)), Ok([[1u8; 4], [3; 4]].concat()));
        v.layout = StereoLayout::TopBottom;
        assert_eq!(crop(&v, (2, 2)), Ok([[2u8; 4], [3; 4]].concat()));
        assert!(crop(&v, (3, 2)).is_err());
    }
}
