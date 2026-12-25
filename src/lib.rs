// ponytail: single-threaded wasm, so static mut is sound; migrate to thread_local!/Cell if threads are added
#![allow(static_mut_refs)]
use wasm_bindgen::prelude::*;

// Raycaster core (CPU) compiled to WebAssembly and exposed to JS via `wasm-bindgen`.
//
// Integration notes for frontend developers:
// - The shared framebuffer is `FRAMEBUFFER` (RGBA, WIDTH x HEIGHT). JS obtains a
//   pointer via `get_framebuffer_ptr()` and builds a `Uint8ClampedArray`/`ImageData`
//   over wasm memory to blit to a `<canvas>` with `putImageData()`.
// - Textures are uploaded once from JS into WASM memory. JS calls `alloc_*` to
//   get a pointer, then copies `ImageData.data` into the returned pointer. After
//   copying, call `set_*_texture_size(w,h)` so the renderer uses the right dims.
// - Call `init()` once after module instantiation to set initial state and render
//   the first frame. On each animation frame call `step(forward, turn, strafe, jump)`
//   which updates player physics and calls `render_scene()` internally.

const WIDTH: usize = 640;
const HEIGHT: usize = 400;
const FB_SIZE: usize = WIDTH * HEIGHT * 4;

// Runtime-generated map: 1 = wall, 0 = empty
static mut MAP_W: usize = 8;
static mut MAP_H: usize = 8;
static mut MAP_SEED: u32 = 0;
// Requested map sizes are clamped to this range (outer walls included)
const MAP_MIN: usize = 5;
const MAP_MAX: usize = 128;
static mut WORLD_MAP_VEC: Option<Vec<i32>> = None;
static mut CEILING_MAP_VEC: Option<Vec<i32>> = None;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = Date, js_name = now)]
    fn date_now() -> f64;
}

// `as u32` alone saturates: Date.now() is larger than u32::MAX, so every seed would be the same.
fn clock_seed(now_ms: f64) -> u32 {
    (now_ms as u64 as u32).max(1)
}

// Small LCG for deterministic pseudo-randomness seeded with Date.now()
fn lcg_next(seed: &mut u32) -> u32 {
    *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
    *seed
}

fn generate_map(w: usize, h: usize, mut seed: u32) {
    let mut v = vec![0i32; w * h];
    let mut ceiling_v = vec![0i32; w * h];

    // outer walls
    for x in 0..w {
        v[x] = 1;
        v[(h - 1) * w + x] = 1;
    }
    for y in 0..h {
        v[y * w] = 1;
        v[y * w + (w - 1)] = 1;
    }

    // random interior walls (sparse)
    for y in 1..(h - 1) {
        for x in 1..(w - 1) {
            let r = (lcg_next(&mut seed) % 100) as u8;
            if r < 18 {
                // ~18% walls
                v[y * w + x] = 1;
            }
        }
    }

    // always leave at least one open cell for the player
    v[w + 1] = 0;

    // Add random ceilings in open areas (creates enclosed rooms)
    // Only add ceilings in cells that are not walls themselves
    for y in 2..(h - 2) {
        for x in 2..(w - 2) {
            if v[y * w + x] == 0 {
                let r = (lcg_next(&mut seed) % 100) as u8;
                // ~12% chance of ceiling in empty cells
                if r < 12 {
                    ceiling_v[y * w + x] = 1;
                }
            }
        }
    }

    unsafe {
        MAP_W = w;
        MAP_H = h;
        WORLD_MAP_VEC = Some(v);
        CEILING_MAP_VEC = Some(ceiling_v);
    }
}

/// Cells of the largest connected open area, so the player never starts boxed in.
fn largest_open_area() -> Vec<(i32, i32)> {
    let (w, h) = unsafe { (MAP_W as i32, MAP_H as i32) };
    let mut seen = vec![false; (w * h) as usize];
    let mut best = Vec::new();
    for start in 0..w * h {
        let mut area = Vec::new();
        let mut todo = vec![(start % w, start / w)];
        while let Some((x, y)) = todo.pop() {
            if map_at(x, y) != 0 || std::mem::replace(&mut seen[(y * w + x) as usize], true) {
                continue;
            }
            area.push((x, y));
            todo.extend([(x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)]);
        }
        if area.len() > best.len() {
            best = area;
        }
    }
    best
}

/// Keep the player where they are if they can move from there, otherwise move them to open ground.
fn place_player() {
    let area = largest_open_area();
    unsafe {
        let cell = (POS_X as i32, POS_Y as i32);
        let inside = area.contains(&cell);
        if inside && is_position_clear(POS_X, POS_Y, COLLIDE_RADIUS) {
            return;
        }
        let (x, y) = if inside { cell } else { area[0] };
        POS_X = x as f32 + 0.5;
        POS_Y = y as f32 + 0.5;
    }
}

/// Build a map with its player position and lamps. A zero width, height or seed means "pick one".
fn new_map(w: usize, h: usize, seed: u32) {
    let seed = if seed == 0 {
        clock_seed(date_now())
    } else {
        seed
    };
    unsafe { MAP_SEED = seed };
    let mut s = seed;
    let w = if w == 0 {
        8 + (lcg_next(&mut s) % 13) as usize // 8..20
    } else {
        w.clamp(MAP_MIN, MAP_MAX)
    };
    let h = if h == 0 {
        8 + (lcg_next(&mut s) % 9) as usize // 8..16
    } else {
        h.clamp(MAP_MIN, MAP_MAX)
    };
    generate_map(w, h, s);
    place_player();
    place_wall_lamps(s);
}

static mut FRAMEBUFFER: [u8; FB_SIZE] = [0; FB_SIZE];

/// One size of a texture. `px` holds RGBA bytes.
struct Level {
    w: usize,
    h: usize,
    px: Vec<u8>,
}

impl Level {
    /// Smooth colour at (u, v), both 0..1, as a little-endian RGBA pixel.
    fn sample(&self, u: f32, v: f32) -> u32 {
        // 8 fraction bits; the float-to-int cast turns negative numbers and NaN into 0
        let x = ((u * self.w as f32 - 0.5) * 256.0) as usize;
        let y = ((v * self.h as f32 - 0.5) * 256.0) as usize;
        let (x0, y0) = ((x >> 8).min(self.w - 1), (y >> 8).min(self.h - 1));
        let (x1, y1) = ((x0 + 1).min(self.w - 1), (y0 + 1).min(self.h - 1));
        let (fx, fy) = ((x & 255) as u32, (y & 255) as u32);
        let texel = |x: usize, y: usize| {
            let i = (y * self.w + x) * 4;
            let p = &self.px[i..i + 4];
            u32::from_le_bytes([p[0], p[1], p[2], p[3]])
        };
        mix(
            mix(texel(x0, y0), texel(x1, y0), fx),
            mix(texel(x0, y1), texel(x1, y1), fx),
            fy,
        )
    }

    /// A copy with half the columns, or half the rows.
    fn halved(&self, across: bool) -> Level {
        let (w, h) = if across {
            ((self.w / 2).max(1), self.h)
        } else {
            (self.w, (self.h / 2).max(1))
        };
        let (dx, dy) = if across {
            (self.w.min(2) - 1, 0)
        } else {
            (0, self.h.min(2) - 1)
        };
        let mut px = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let a = (y * (1 + dy) * self.w + x * (1 + dx)) * 4;
                let b = a + (dy * self.w + dx) * 4;
                px.extend(
                    (0..4)
                        .map(|c| (self.px[a + c] as u16 + self.px[b + c] as u16).div_ceil(2) as u8),
                );
            }
        }
        Level { w, h, px }
    }
}

/// Blend two pixels; `t` runs from 0 (only `a`) to 256 (only `b`). Works on two channels at a time.
fn mix(a: u32, b: u32, t: u32) -> u32 {
    const M: u32 = 0x00ff_00ff;
    let rb = ((a & M) * (256 - t) + (b & M) * t) >> 8;
    let ga = ((a >> 8) & M) * (256 - t) + ((b >> 8) & M) * t;
    (rb & M) | (ga & !M)
}

/// A texture and its smaller copies, halved separately across and down. Reading the copy with about
/// one texel per screen pixel on each axis keeps far and slanted surfaces smooth instead of noisy.
struct Texture {
    base: Level,
    // half size and smaller: `small[down * SMALL + across]`
    small: Vec<Level>,
}

const SMALL: usize = 8;

impl Texture {
    const fn new() -> Texture {
        let px = Vec::new();
        Texture {
            base: Level { w: 0, h: 0, px },
            small: Vec::new(),
        }
    }

    fn alloc(&mut self, w: usize, h: usize) -> *mut u8 {
        let bytes = match w.checked_mul(h).and_then(|p| p.checked_mul(4)) {
            Some(b) => b,
            None => return std::ptr::null_mut(),
        };
        self.small.clear();
        self.base = Level {
            w,
            h,
            px: vec![0; bytes],
        };
        self.base.px.as_mut_ptr()
    }

    /// Upload pointer. Without an earlier `alloc` there is room for 256x256 pixels.
    fn ptr(&mut self) -> *mut u8 {
        if self.base.px.is_empty() {
            return self.alloc(256, 256);
        }
        self.base.px.as_mut_ptr()
    }

    /// Called when the pixels are in place: set the size and build the smaller copies.
    fn finish(&mut self, w: usize, h: usize) {
        self.small.clear();
        self.base.w = w;
        self.base.h = h;
        if !self.is_ready() {
            return;
        }
        let mut row = self.base.halved(true).halved(false);
        for _ in 0..SMALL {
            let mut level = row.halved(false);
            std::mem::swap(&mut level, &mut row);
            for _ in 0..SMALL {
                let next = level.halved(true);
                self.small.push(std::mem::replace(&mut level, next));
            }
        }
    }

    fn is_ready(&self) -> bool {
        let bytes = self.base.w.saturating_mul(self.base.h).saturating_mul(4);
        bytes > 0 && self.base.px.len() >= bytes
    }

    /// The copy to read when one screen pixel covers `du` by `dv` of the texture (0..1).
    fn level(&self, du: f32, dv: f32) -> &Level {
        // nearest power of two: 0 up to 1.41 texels per pixel, 1 up to 2.83, ...
        let steps = |texels: f32| ((texels.max(1.0).log2() + 0.5) as usize).min(SMALL);
        let across = steps(du * self.base.w as f32);
        let down = steps(dv * self.base.h as f32);
        if across + down == 0 || self.small.is_empty() {
            return &self.base;
        }
        let pick = |n: usize| n.max(1) - 1;
        &self.small[pick(down) * SMALL + pick(across)]
    }
}

static mut WALL_TEX: Texture = Texture::new();
static mut FLOOR_TEX: Texture = Texture::new();
static mut SKY_TEX: Texture = Texture::new();
static mut CEILING_TEX: Texture = Texture::new();
static mut SPRITE_TEX: Texture = Texture::new();

// Sprite system: entities with position, orientation, and type
#[derive(Clone, Copy)]
struct Sprite {
    x: f32, // world X position
    y: f32, // world Y position
    #[allow(dead_code)]
    sprite_type: u32, // which sprite atlas row to use
    orientation_x: f32, // orientation vector X (perpendicular to wall for wall sprites)
    orientation_y: f32, // orientation vector Y
    num_frames: u32, // number of rotation frames in atlas (typically 8)
    height: f32, // sprite height in world units
}

static mut SPRITES: Option<Vec<Sprite>> = None;

// Wall-mounted sprites are built from three atlas frames, so they stay attached from every angle:
// a plate flat on the wall, an arm sticking out of it, and a lantern that turns to the player.
const WALL_SPRITE_FRAMES: u32 = 3;
// Where the lantern hangs along the arm, as a fraction of the frame width
const LANTERN_AXIS: f32 = 0.46;

// Half the view width at distance 1; sets the field of view
const PLANE_LEN: f32 = 0.66;

// Player state
static mut POS_X: f32 = 2.5;
static mut POS_Y: f32 = 2.5;
static mut DIR_X: f32 = -1.0;
static mut DIR_Y: f32 = 0.0;
static mut PLANE_X: f32 = 0.0;
static mut PLANE_Y: f32 = PLANE_LEN;
static mut JUMP_OFFSET: f32 = 0.0;
static mut JUMP_VY: f32 = 0.0;
// camera height factor (0.0 top, 1.0 bottom). default 0.6
static mut CAMERA_HEIGHT_FACTOR: f32 = 0.5;

fn map_at(x: i32, y: i32) -> i32 {
    unsafe {
        let w = MAP_W;
        let h = MAP_H;
        if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
            1
        } else if let Some(ref v) = WORLD_MAP_VEC {
            v[(y as usize) * w + (x as usize)]
        } else {
            1
        }
    }
}

fn has_ceiling(x: i32, y: i32) -> bool {
    unsafe {
        let w = MAP_W;
        let h = MAP_H;
        if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
            false
        } else if let Some(ref v) = CEILING_MAP_VEC {
            v[(y as usize) * w + (x as usize)] != 0
        } else {
            false
        }
    }
}

/// Draw a premultiplied pixel over the framebuffer. `shade` darkens it and `cover` (0..1) fades it.
fn blend_pixel(x: usize, y: usize, colour: u32, shade: f32, cover: f32) {
    let i = (y * WIDTH + x) * 4;
    unsafe {
        let dst = &mut FRAMEBUFFER[i..i + 4];
        let under = u32::from_le_bytes([dst[0], dst[1], dst[2], dst[3]]);
        let alpha = (colour >> 24) as f32 / 255.0;
        // keep alpha out of the shading: dark is not the same as transparent
        let lit = mix(0, colour, (shade * 256.0) as u32) & 0x00ff_ffff;
        let over = mix(under, 0, (alpha * 256.0) as u32).wrapping_add(lit) | 0xff00_0000;
        dst.copy_from_slice(&mix(under, over, (cover * 256.0) as u32).to_le_bytes());
    }
}

/// Draw an opaque pixel, darkened by `shade`.
fn put_pixel(x: usize, y: usize, colour: u32, shade: f32) {
    let i = (y * WIDTH + x) * 4;
    let lit = mix(0, colour, (shade * 256.0) as u32) | 0xff00_0000;
    unsafe { FRAMEBUFFER[i..i + 4].copy_from_slice(&lit.to_le_bytes()) };
}

/// The wall slice seen in one screen column.
struct Column {
    dist: f32,
    // fraction along the wall cell, and how much of it one screen column covers
    u: f32,
    du: f32,
    shade: f32,
    // screen rows of the wall edges, not rounded and not clipped
    top: f32,
    bottom: f32,
}

fn cast_column(x: usize, center: f32) -> Column {
    let (pos_x, pos_y, dir_x, dir_y, plane_x, plane_y) =
        unsafe { (POS_X, POS_Y, DIR_X, DIR_Y, PLANE_X, PLANE_Y) };
    let camera_x = 2.0 * x as f32 / WIDTH as f32 - 1.0;
    let ray_dir_x = dir_x + plane_x * camera_x;
    let ray_dir_y = dir_y + plane_y * camera_x;

    let mut map_x = pos_x as i32;
    let mut map_y = pos_y as i32;

    let delta_dist_x = if ray_dir_x == 0.0 {
        f32::INFINITY
    } else {
        (1.0 / ray_dir_x).abs()
    };
    let delta_dist_y = if ray_dir_y == 0.0 {
        f32::INFINITY
    } else {
        (1.0 / ray_dir_y).abs()
    };

    let (step_x, mut side_dist_x) = if ray_dir_x < 0.0 {
        (-1, (pos_x - map_x as f32) * delta_dist_x)
    } else {
        (1, (map_x as f32 + 1.0 - pos_x) * delta_dist_x)
    };
    let (step_y, mut side_dist_y) = if ray_dir_y < 0.0 {
        (-1, (pos_y - map_y as f32) * delta_dist_y)
    } else {
        (1, (map_y as f32 + 1.0 - pos_y) * delta_dist_y)
    };

    let mut side;
    loop {
        if side_dist_x < side_dist_y {
            side_dist_x += delta_dist_x;
            map_x += step_x;
            side = 0;
        } else {
            side_dist_y += delta_dist_y;
            map_y += step_y;
            side = 1;
        }
        if map_at(map_x, map_y) > 0 {
            break;
        }
    }

    // `through` is the axis the ray crosses the wall on, `along` the one that runs along the wall
    let (dist, along, ray_along, ray_through, plane_along, plane_through) = if side == 0 {
        let dist = (map_x as f32 - pos_x + (1 - step_x) as f32 / 2.0) / ray_dir_x;
        (dist, pos_y, ray_dir_y, ray_dir_x, plane_y, plane_x)
    } else {
        let dist = (map_y as f32 - pos_y + (1 - step_y) as f32 / 2.0) / ray_dir_y;
        (dist, pos_x, ray_dir_x, ray_dir_y, plane_x, plane_y)
    };
    let hit = along + dist * ray_along;
    let du = dist * (plane_along - ray_along * plane_through / ray_through) * 2.0 / WIDTH as f32;

    let shade = (1.0 / (1.0 + dist * 0.3)).min(1.0);
    let half_height = HEIGHT as f32 / dist / 2.0;
    Column {
        dist,
        u: hit - hit.floor(),
        du: du.abs(),
        shade: if side == 1 { shade * 0.7 } else { shade },
        top: center - half_height,
        bottom: center + half_height,
    }
}

fn render_scene() {
    // Camera center determined by CAMERA_HEIGHT_FACTOR (0.0..1.0)
    let base_center: f32 = (HEIGHT as f32) * unsafe { CAMERA_HEIGHT_FACTOR };
    // scale physical jump height to screen offset
    let center: f32 = base_center + unsafe { JUMP_OFFSET } * HEIGHT as f32 * 0.25;

    let columns: Vec<Column> = (0..WIDTH).map(|x| cast_column(x, center)).collect();

    render_sky(&columns, center, base_center);
    render_flat(&columns, center, true);
    render_flat(&columns, center, false);
    render_walls(&columns);
    render_sprites(&columns, center);
}

/// Fill the background above the walls with sky, and everything else with a base colour.
fn render_sky(columns: &[Column], center: f32, base_center: f32) {
    let (dir_x, dir_y, plane_x, plane_y) = unsafe { (DIR_X, DIR_Y, PLANE_X, PLANE_Y) };
    let sky = unsafe { &SKY_TEX };
    // The ray direction gives the horizontal position in the sky (longitude)
    let us: Vec<f32> = (0..WIDTH)
        .map(|x| {
            let camera_x = 2.0 * x as f32 / WIDTH as f32 - 1.0;
            let angle = (dir_y + plane_y * camera_x).atan2(dir_x + plane_x * camera_x);
            angle / (2.0 * std::f32::consts::PI) + 0.5
        })
        .collect();
    let du = 2.0 * PLANE_LEN / WIDTH as f32 / (2.0 * std::f32::consts::PI);
    // Use base_center (without jump offset) so the sky does not stretch during a jump
    let level = sky.is_ready().then(|| sky.level(du, 1.0 / base_center));

    for y in 0..HEIGHT {
        let above = (y as f32) < center;
        let v = (y as f32 / base_center).clamp(0.0, 1.0);
        for x in 0..WIDTH {
            // hidden behind the wall; its soft edge rows still need a background
            if y as f32 >= columns[x].top + 1.0 && (y as f32) < columns[x].bottom - 1.0 {
                continue;
            }
            let colour = match (above, level) {
                (true, Some(level)) => level.sample(us[x], v),
                (true, None) => 0xffc8_7850, // blue
                (false, _) => 0xff3c_3c3c,   // grey
            };
            put_pixel(x, y, colour, 1.0);
        }
    }
}

/// Render the floor, or the ceiling cells above the horizon, with perspective-correct casting.
fn render_flat(columns: &[Column], center: f32, floor: bool) {
    let (pos_x, pos_y, dir_x, dir_y, plane_x, plane_y) =
        unsafe { (POS_X, POS_Y, DIR_X, DIR_Y, PLANE_X, PLANE_Y) };
    let texture = unsafe {
        if floor {
            &FLOOR_TEX
        } else {
            &CEILING_TEX
        }
    };
    if !texture.is_ready() {
        return;
    }
    for y in 0..HEIGHT {
        // rows below (floor) or above (ceiling) the horizon, measured at the middle of the pixel
        let p = (y as f32 + 0.5 - center) * if floor { 1.0 } else { -1.0 };
        if p < 0.5 {
            continue;
        }
        let row_distance = (0.5 * HEIGHT as f32) / p;
        let step = row_distance * 2.0 / WIDTH as f32;
        let (step_x, step_y) = (step * plane_x, step * plane_y);
        // one row further covers this much ground along the view direction
        let depth = row_distance / p;
        let level = texture.level(
            step_x.abs().max(depth * dir_x.abs()),
            step_y.abs().max(depth * dir_y.abs()),
        );
        let shade = (1.0 / (1.0 + row_distance * 0.15)).min(1.0);

        let mut world_x = pos_x + row_distance * (dir_x - plane_x);
        let mut world_y = pos_y + row_distance * (dir_y - plane_y);
        for (x, column) in columns.iter().enumerate() {
            let (wx, wy) = (world_x, world_y);
            world_x += step_x;
            world_y += step_y;
            let visible = if floor {
                y as f32 + 1.0 > column.bottom
            } else {
                (y as f32) < column.top && has_ceiling(wx.floor() as i32, wy.floor() as i32)
            };
            if visible {
                put_pixel(x, y, level.sample(wx - wx.floor(), wy - wy.floor()), shade);
            }
        }
    }
}

fn render_walls(columns: &[Column]) {
    let texture = unsafe { &WALL_TEX };
    for (x, column) in columns.iter().enumerate() {
        let height = column.bottom - column.top;
        let level = texture
            .is_ready()
            .then(|| texture.level(column.du, 1.0 / height));
        let first = column.top.max(0.0) as usize;
        let last = (column.bottom.ceil().max(0.0) as usize).min(HEIGHT);
        for y in first..last {
            let row = y as f32;
            let v = ((row + 0.5 - column.top) / height).clamp(0.0, 1.0);
            let colour = level.map_or(0xff64_6464, |l| l.sample(column.u, v));
            // the part of this pixel inside the wall, which softens the top and bottom edges
            let cover = (row + 1.0).min(column.bottom) - row.max(column.top);
            if cover >= 1.0 {
                put_pixel(x, y, colour, column.shade);
            } else {
                blend_pixel(x, y, colour | 0xff00_0000, column.shade, cover.max(0.0));
            }
        }
    }
}

/// Position in front of the camera: (right, forward), with right in units of the camera plane.
fn to_camera(x: f32, y: f32) -> (f32, f32) {
    unsafe {
        let (x, y) = (x - POS_X, y - POS_Y);
        let inv_det = 1.0 / (PLANE_X * DIR_Y - DIR_X * PLANE_Y);
        (
            inv_det * (DIR_Y * x - DIR_X * y),
            inv_det * (-PLANE_Y * x + PLANE_X * y),
        )
    }
}

/// Draw one atlas frame on an upright panel that stands from `a` (left edge of the frame) to `b`,
/// both in camera space. Walls in front of the panel hide it.
fn draw_panel(
    columns: &[Column],
    center: f32,
    a: (f32, f32),
    b: (f32, f32),
    height: f32,
    frame: (u32, u32),
) {
    let texture = unsafe { &SPRITE_TEX };
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let frame_width = 1.0 / frame.1 as f32;
    let left = frame.0 as f32 * frame_width;
    // where the view ray of a column crosses the panel, 0 at `a` and 1 at `b`
    let cross = |camera_x: f32| (camera_x * a.1 - a.0) / (dx - camera_x * dy);
    let camera_step = 2.0 / WIDTH as f32;

    for (x, column) in columns.iter().enumerate() {
        let camera_x = x as f32 * camera_step - 1.0;
        let s = cross(camera_x);
        if !(0.0..=1.0).contains(&s) {
            continue;
        }
        let dist = a.1 + s * dy;
        // Skip panels behind the camera, or so close that they would be scaled without limit
        if dist <= 0.1 || dist >= column.dist {
            continue;
        }
        let screen_height = HEIGHT as f32 / dist * height;
        let top = center - screen_height / 2.0;
        let du = (cross(camera_x + camera_step) - s).abs().min(1.0) * frame_width;
        let level = texture.level(du, 1.0 / screen_height);
        // stay half a texel inside the frame, so the next one does not show at the edge
        let margin = (0.5 / level.w as f32).min(frame_width / 2.0);
        let u = (left + s * frame_width).clamp(left + margin, left + frame_width - margin);
        let shade = (1.0 / (1.0 + dist * 0.3)).min(1.0);

        let first = top.max(0.0) as usize;
        let last = ((top + screen_height).ceil().max(0.0) as usize).min(HEIGHT);
        for y in first..last {
            let colour = level.sample(u, (y as f32 + 0.5 - top) / screen_height);
            if colour >> 24 > 0 {
                blend_pixel(x, y, colour, shade, 1.0);
            }
        }
    }
}

fn render_sprites(columns: &[Column], center: f32) {
    let (sprites, texture) = unsafe {
        match SPRITES {
            Some(ref sprites) if SPRITE_TEX.is_ready() => (sprites, &SPRITE_TEX),
            _ => return,
        }
    };

    // Sort by distance (far to near) for painter's algorithm
    let mut order: Vec<(f32, &Sprite)> =
        sprites.iter().map(|s| (to_camera(s.x, s.y).1, s)).collect();
    order.sort_by(|a, b| b.0.total_cmp(&a.0));

    for (_, sprite) in order {
        let frame_aspect = texture.base.w as f32 / sprite.num_frames as f32 / texture.base.h as f32;
        // One world unit is wider than it is high on screen; undo that to keep the frame's shape
        let unit_aspect = 2.0 * PLANE_LEN * HEIGHT as f32 / WIDTH as f32;
        let width = sprite.height * frame_aspect * unit_aspect;
        let panel = |a, b, frame| {
            draw_panel(
                columns,
                center,
                a,
                b,
                sprite.height,
                (frame, sprite.num_frames),
            )
        };
        // a panel that always faces the player
        let facing = |x: f32, y: f32, frame| {
            let (right, forward) = to_camera(x, y);
            let half = width / 2.0 / PLANE_LEN;
            panel((right - half, forward), (right + half, forward), frame);
        };

        let (x, y, out_x, out_y) = (
            sprite.x,
            sprite.y,
            sprite.orientation_x,
            sprite.orientation_y,
        );
        if sprite.num_frames == WALL_SPRITE_FRAMES {
            let (side_x, side_y) = (-out_y * width / 2.0, out_x * width / 2.0);
            panel(
                to_camera(x - side_x, y - side_y),
                to_camera(x + side_x, y + side_y),
                0,
            );
            panel(
                to_camera(x, y),
                to_camera(x + out_x * width, y + out_y * width),
                1,
            );
            let reach = width * LANTERN_AXIS;
            facing(x + out_x * reach, y + out_y * reach, 2);
        } else {
            // Angle between the way the sprite faces and the direction to the player.
            // Frame 0 = front (sprite facing you), then clockwise around the sprite.
            let view_angle = unsafe { (POS_Y - y).atan2(POS_X - x) };
            let turn = (view_angle - out_y.atan2(out_x)) / (2.0 * std::f32::consts::PI);
            let frames = sprite.num_frames as f32;
            facing(
                x,
                y,
                (turn.rem_euclid(1.0) * frames).round() as u32 % sprite.num_frames,
            );
        }
    }
}

#[wasm_bindgen]
pub fn get_width() -> u32 {
    WIDTH as u32
}

#[wasm_bindgen]
pub fn get_height() -> u32 {
    HEIGHT as u32
}

#[wasm_bindgen]
pub fn get_framebuffer_ptr() -> *const u8 {
    #[allow(static_mut_refs)]
    unsafe {
        FRAMEBUFFER.as_ptr()
    }
}

// max/min (not clamp) so a NaN from JS collapses to 0 instead of propagating
#[allow(clippy::manual_clamp)]
#[wasm_bindgen]
pub fn set_camera_height_factor(f: f32) {
    unsafe {
        CAMERA_HEIGHT_FACTOR = f.max(0.0).min(1.0);
    }
}

#[wasm_bindgen]
pub fn get_camera_height_factor() -> f32 {
    unsafe { CAMERA_HEIGHT_FACTOR }
}

#[wasm_bindgen]
pub fn get_rot_speed() -> f32 {
    // rotation speed used in `step` (radians per frame)
    0.03
}

#[wasm_bindgen]
pub fn rotate_by(angle: f32) {
    let a = angle;
    unsafe {
        let old_dir_x = DIR_X;
        DIR_X = DIR_X * a.cos() - DIR_Y * a.sin();
        DIR_Y = old_dir_x * a.sin() + DIR_Y * a.cos();

        let old_plane_x = PLANE_X;
        PLANE_X = PLANE_X * a.cos() - PLANE_Y * a.sin();
        PLANE_Y = old_plane_x * a.sin() + PLANE_Y * a.cos();
    }
}

#[wasm_bindgen]
pub fn get_wall_texture_ptr() -> *mut u8 {
    unsafe { WALL_TEX.ptr() }
}

#[wasm_bindgen]
pub fn set_wall_texture_size(w: usize, h: usize) {
    unsafe { WALL_TEX.finish(w, h) }
}

#[wasm_bindgen]
pub fn get_floor_texture_ptr() -> *mut u8 {
    unsafe { FLOOR_TEX.ptr() }
}

#[wasm_bindgen]
pub fn alloc_wall_texture(w: usize, h: usize) -> *mut u8 {
    unsafe { WALL_TEX.alloc(w, h) }
}

#[wasm_bindgen]
pub fn alloc_floor_texture(w: usize, h: usize) -> *mut u8 {
    unsafe { FLOOR_TEX.alloc(w, h) }
}

#[wasm_bindgen]
pub fn set_floor_texture_size(w: usize, h: usize) {
    unsafe { FLOOR_TEX.finish(w, h) }
}

#[wasm_bindgen]
pub fn get_sky_texture_ptr() -> *mut u8 {
    unsafe { SKY_TEX.ptr() }
}

#[wasm_bindgen]
pub fn alloc_sky_texture(w: usize, h: usize) -> *mut u8 {
    unsafe { SKY_TEX.alloc(w, h) }
}

#[wasm_bindgen]
pub fn set_sky_texture_size(w: usize, h: usize) {
    unsafe { SKY_TEX.finish(w, h) }
}

#[wasm_bindgen]
pub fn get_ceiling_texture_ptr() -> *mut u8 {
    unsafe { CEILING_TEX.ptr() }
}

#[wasm_bindgen]
pub fn alloc_ceiling_texture(w: usize, h: usize) -> *mut u8 {
    unsafe { CEILING_TEX.alloc(w, h) }
}

#[wasm_bindgen]
pub fn set_ceiling_texture_size(w: usize, h: usize) {
    unsafe { CEILING_TEX.finish(w, h) }
}

#[wasm_bindgen]
pub fn alloc_sprite_texture(w: usize, h: usize) -> *mut u8 {
    unsafe { SPRITE_TEX.alloc(w, h) }
}

#[wasm_bindgen]
pub fn set_sprite_texture_size(w: usize, h: usize) {
    unsafe {
        // Transparency comes from alpha. In an atlas without any, near-black pixels are transparent.
        let px = &mut SPRITE_TEX.base.px;
        let opaque = px.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
        for p in px.as_chunks_mut::<4>().0 {
            if opaque && p[..3].iter().all(|&c| c <= 10) {
                p[3] = 0;
            }
            // premultiply, so transparent pixels do not darken the edges when blended
            let alpha = p[3] as u16;
            p[..3]
                .iter_mut()
                .for_each(|c| *c = (*c as u16 * alpha / 255) as u8);
        }
        SPRITE_TEX.finish(w, h);
    }
}

#[wasm_bindgen]
pub fn get_sprite_texture_ptr() -> *mut u8 {
    unsafe { SPRITE_TEX.ptr() }
}

/// Clear all sprites from the world
#[wasm_bindgen]
pub fn clear_sprites() {
    unsafe {
        SPRITES = Some(Vec::new());
    }
}

/// Add a sprite to the world
/// sprite_type: which row in the sprite atlas (0 = first row)
/// num_frames: how many directional frames (typically 8 for full rotation)
/// orientation_x, orientation_y: the direction the sprite "faces" (should be normalized)
#[wasm_bindgen]
pub fn add_sprite(
    x: f32,
    y: f32,
    sprite_type: u32,
    orientation_x: f32,
    orientation_y: f32,
    num_frames: u32,
    height: f32,
) {
    unsafe {
        if SPRITES.is_none() {
            SPRITES = Some(Vec::new());
        }

        let num_frames = num_frames.max(1);

        // Normalize orientation vector
        let len = (orientation_x * orientation_x + orientation_y * orientation_y).sqrt();
        let (norm_x, norm_y) = if len > 0.0001 {
            (orientation_x / len, orientation_y / len)
        } else {
            (1.0, 0.0)
        };

        if let Some(ref mut sprites) = SPRITES {
            sprites.push(Sprite {
                x,
                y,
                sprite_type,
                orientation_x: norm_x,
                orientation_y: norm_y,
                num_frames,
                height,
            });
        }
    }
}

/// Get the number of sprites in the world
#[wasm_bindgen]
pub fn get_sprite_count() -> u32 {
    unsafe {
        if let Some(ref sprites) = SPRITES {
            sprites.len() as u32
        } else {
            0
        }
    }
}

fn place_wall_lamps(seed: u32) {
    unsafe {
        SPRITES = Some(Vec::new());

        let mw = MAP_W as i32;
        let mh = MAP_H as i32;
        let mut lamp_seed = seed;

        for y in 1..(mh - 1) {
            for x in 1..(mw - 1) {
                if map_at(x, y) != 0 {
                    let north_open = map_at(x, y - 1) == 0;
                    let south_open = map_at(x, y + 1) == 0;
                    let east_open = map_at(x + 1, y) == 0;
                    let west_open = map_at(x - 1, y) == 0;

                    let r = (lcg_next(&mut lamp_seed) % 100) as u8;
                    if r < 20 {
                        let open_sides = [north_open, south_open, east_open, west_open]
                            .iter()
                            .filter(|&&open| open)
                            .count();

                        if open_sides > 0 && open_sides <= 2 {
                            // Direction from the wall into the open cell
                            let (dx, dy) = if north_open {
                                (0.0, -1.0)
                            } else if south_open {
                                (0.0, 1.0)
                            } else if east_open {
                                (1.0, 0.0)
                            } else {
                                (-1.0, 0.0)
                            };
                            // just off the wall face, so the wall does not hide the plate
                            add_sprite(
                                x as f32 + 0.5 + dx * 0.505,
                                y as f32 + 0.5 + dy * 0.505,
                                0,
                                dx,
                                dy,
                                WALL_SPRITE_FRAMES,
                                0.8,
                            );
                        }
                    }
                }
            }
        }
    }
}

#[wasm_bindgen]
pub fn init() {
    unsafe {
        POS_X = 2.5;
        POS_Y = 2.5;
        DIR_X = -1.0;
        DIR_Y = 0.0;
        PLANE_X = 0.0;
        PLANE_Y = PLANE_LEN;
    }
    // Generate a new random map on each init (seeded from Date.now())
    new_map(0, 0, 0);

    render_scene();
}

// Collision buffer in meters: the player stops this far before a wall
const COLLIDE_RADIUS: f32 = 0.15;

// Helper: test if position is collision-free by checking a circle around it
fn is_position_clear(x: f32, y: f32, radius: f32) -> bool {
    // Diamond-shaped collision detection using Manhattan distance.
    // This creates a hitbox rotated 45° that's more forgiving at corners
    // than a circle, allowing smooth sliding through diagonal corner gaps.
    // A point (px, py) collides with wall at (wx, wy) if:
    //   |px - closest_x| + |py - closest_y| < radius

    let min_grid_x = (x - radius).floor() as i32;
    let max_grid_x = (x + radius).ceil() as i32;
    let min_grid_y = (y - radius).floor() as i32;
    let max_grid_y = (y + radius).ceil() as i32;

    for grid_y in min_grid_y..=max_grid_y {
        for grid_x in min_grid_x..=max_grid_x {
            if map_at(grid_x, grid_y) != 0 {
                // Found a wall cell at [grid_x, grid_x+1) x [grid_y, grid_y+1)

                // Find closest point on this wall cell to player position
                let closest_x = x.max(grid_x as f32).min((grid_x + 1) as f32);
                let closest_y = y.max(grid_y as f32).min((grid_y + 1) as f32);

                // Use Manhattan distance (diamond shape) for collision
                let dx = (x - closest_x).abs();
                let dy = (y - closest_y).abs();
                let manhattan_distance = dx + dy;

                if manhattan_distance < radius {
                    return false; // Collision detected
                }
            }
        }
    }
    true
}

#[wasm_bindgen]
pub fn step(forward: f32, turn: f32, strafe: f32, jump: f32, dt: f32) {
    // Detect collision and return the surface normal of the wall being hit.
    // Returns None if no collision, Some((nx, ny)) with the wall normal if collision.
    // For Manhattan offset: diagonal edges have normals like (±1/√2, ±1/√2)
    // For straight walls: normals are (±1, 0) or (0, ±1)
    fn detect_collision_normal(x: f32, y: f32, radius: f32) -> Option<(f32, f32)> {
        let min_grid_x = (x - radius).floor() as i32;
        let max_grid_x = (x + radius).ceil() as i32;
        let min_grid_y = (y - radius).floor() as i32;
        let max_grid_y = (y + radius).ceil() as i32;

        let mut closest_dist = f32::INFINITY;
        let mut best_normal: Option<(f32, f32)> = None;

        for grid_y in min_grid_y..=max_grid_y {
            for grid_x in min_grid_x..=max_grid_x {
                if map_at(grid_x, grid_y) != 0 {
                    // Wall cell bounds
                    let wx0 = grid_x as f32;
                    let wx1 = (grid_x + 1) as f32;
                    let wy0 = grid_y as f32;
                    let wy1 = (grid_y + 1) as f32;

                    // Closest point on cell
                    let closest_x = x.max(wx0).min(wx1);
                    let closest_y = y.max(wy0).min(wy1);

                    let dx = x - closest_x;
                    let dy = y - closest_y;
                    let manhattan_dist = dx.abs() + dy.abs();

                    if manhattan_dist < radius && manhattan_dist < closest_dist {
                        closest_dist = manhattan_dist;

                        // Determine which surface: axis-aligned wall or diagonal corner
                        let on_left = (closest_x - wx0).abs() < 0.001;
                        let on_right = (closest_x - wx1).abs() < 0.001;
                        let on_bottom = (closest_y - wy0).abs() < 0.001;
                        let on_top = (closest_y - wy1).abs() < 0.001;

                        // Check if at corner (diagonal edge of Manhattan offset)
                        let at_corner = (on_left || on_right) && (on_bottom || on_top);

                        if at_corner {
                            // Diagonal edge - normal points away from corner
                            // Normalize the diagonal normal
                            let inv_sqrt2 = 0.707_106_77; // 1/sqrt(2)
                            let nx = dx.signum() * inv_sqrt2;
                            let ny = dy.signum() * inv_sqrt2;
                            best_normal = Some((nx, ny));
                        } else {
                            // Straight edge - axis-aligned normal
                            if dx.abs() > dy.abs() {
                                best_normal = Some((dx.signum(), 0.0));
                            } else {
                                best_normal = Some((0.0, dy.signum()));
                            }
                        }
                    }
                }
            }
        }

        best_normal
    }

    // Physics-based wall sliding: project movement vector onto wall tangent.
    // When hitting a wall, decompose the force into parallel (tangent) and
    // perpendicular (normal) components. Only the tangent component produces movement.
    fn slide_move(start_x: f32, start_y: f32, dx: f32, dy: f32, radius: f32) -> (f32, f32) {
        let target_x = start_x + dx;
        let target_y = start_y + dy;

        // 1. Try full movement - no collision
        if is_position_clear(target_x, target_y, radius) {
            return (target_x, target_y);
        }

        // 2. Collision detected - find the wall normal at target position
        if let Some((nx, ny)) = detect_collision_normal(target_x, target_y, radius) {
            // Project movement vector onto wall tangent (perpendicular to normal)
            // Tangent vector: rotate normal by 90° => tangent = (-ny, nx)
            let tx = -ny;
            let ty = nx;

            // Project (dx, dy) onto tangent: dot product with tangent vector
            let projection = dx * tx + dy * ty;

            // Movement along wall = projection * tangent_direction
            let slide_dx = projection * tx;
            let slide_dy = projection * ty;

            let slide_x = start_x + slide_dx;
            let slide_y = start_y + slide_dy;

            // Verify the slide position is valid
            if is_position_clear(slide_x, slide_y, radius) {
                return (slide_x, slide_y);
            }
        }

        // 3. Fallback: try axis-aligned sliding (for edge cases)
        let abs_dx = dx.abs();
        let abs_dy = dy.abs();

        if abs_dx > abs_dy {
            if is_position_clear(target_x, start_y, radius) {
                return (target_x, start_y);
            }
            if is_position_clear(start_x, target_y, radius) {
                return (start_x, target_y);
            }
        } else {
            if is_position_clear(start_x, target_y, radius) {
                return (start_x, target_y);
            }
            if is_position_clear(target_x, start_y, radius) {
                return (target_x, start_y);
            }
        }

        // No movement possible
        (start_x, start_y)
    }

    // Movement speeds are in world units per second, but code previously
    // used per-frame constants. We'll treat them as per-second and multiply
    // by dt so motion is framerate-independent.
    let move_speed = 2.5; // meters per second (forward/back)
    let rot_speed = 2.0; // radians per second
                         // More realistic jump physics (m/s and m/s^2). Increase gravity
                         // to make the arc quicker while keeping a reasonable apex.
    let jump_initial_v: f32 = 4.0; // m/s
    let gravity: f32 = 18.0; // m/s^2 (stronger for snappier arc)

    unsafe {
        if forward.abs() > 0.01 {
            let dx = DIR_X * move_speed * forward * dt;
            let dy = DIR_Y * move_speed * forward * dt;
            let (new_x, new_y) = slide_move(POS_X, POS_Y, dx, dy, COLLIDE_RADIUS);
            POS_X = new_x;
            POS_Y = new_y;
        }

        if strafe.abs() > 0.01 {
            let dx = PLANE_X * move_speed * strafe * dt;
            let dy = PLANE_Y * move_speed * strafe * dt;
            let (new_x, new_y) = slide_move(POS_X, POS_Y, dx, dy, COLLIDE_RADIUS);
            POS_X = new_x;
            POS_Y = new_y;
        }

        if turn.abs() > 0.01 {
            let angle = rot_speed * turn * dt;
            let old_dir_x = DIR_X;
            DIR_X = DIR_X * angle.cos() - DIR_Y * angle.sin();
            DIR_Y = old_dir_x * angle.sin() + DIR_Y * angle.cos();

            let old_plane_x = PLANE_X;
            PLANE_X = PLANE_X * angle.cos() - PLANE_Y * angle.sin();
            PLANE_Y = old_plane_x * angle.sin() + PLANE_Y * angle.cos();
        }

        if jump > 0.5 && JUMP_OFFSET == 0.0 && JUMP_VY == 0.0 {
            JUMP_VY = jump_initial_v;
        }

        if JUMP_VY != 0.0 || JUMP_OFFSET != 0.0 {
            // integrate using dt (simple Euler integration)
            JUMP_OFFSET += JUMP_VY * dt;
            JUMP_VY -= gravity * dt;
            if JUMP_OFFSET <= 0.0 {
                JUMP_OFFSET = 0.0;
                JUMP_VY = 0.0;
            }
        }
    }

    render_scene();
}

#[wasm_bindgen]
pub fn get_pos_x() -> f32 {
    unsafe { POS_X }
}

#[wasm_bindgen]
pub fn get_pos_y() -> f32 {
    unsafe { POS_Y }
}

#[wasm_bindgen]
pub fn get_dir_x() -> f32 {
    unsafe { DIR_X }
}

#[wasm_bindgen]
pub fn get_dir_y() -> f32 {
    unsafe { DIR_Y }
}

#[wasm_bindgen]
pub fn get_plane_x() -> f32 {
    unsafe { PLANE_X }
}

#[wasm_bindgen]
pub fn get_plane_y() -> f32 {
    unsafe { PLANE_Y }
}

#[wasm_bindgen]
pub fn get_map_w() -> u32 {
    unsafe { MAP_W as u32 }
}

#[wasm_bindgen]
pub fn get_map_h() -> u32 {
    unsafe { MAP_H as u32 }
}

#[wasm_bindgen]
pub fn get_map_ptr() -> *const i32 {
    #[allow(static_mut_refs)]
    unsafe {
        if let Some(ref v) = WORLD_MAP_VEC {
            v.as_ptr()
        } else {
            std::ptr::null()
        }
    }
}

/// Seed of the current map: passing it to `regenerate_map` rebuilds the same map.
#[wasm_bindgen]
pub fn get_map_seed() -> u32 {
    unsafe { MAP_SEED }
}

#[wasm_bindgen]
pub fn regenerate_map(seed: u32) {
    regenerate_map_with_size(0, 0, seed);
}

#[wasm_bindgen]
pub fn regenerate_map_with_size(w: u32, h: u32, seed: u32) {
    new_map(w as usize, h as usize, seed);
    render_scene();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    // The renderer keeps its state in statics, so tests take turns.
    static STATE: Mutex<()> = Mutex::new(());
    fn lock() -> MutexGuard<'static, ()> {
        STATE.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Load a map from rows of '#' (wall) and '.' (open) and put the player at (x, y) facing -x.
    fn load(rows: &[&str], x: f32, y: f32) {
        let cells = rows
            .iter()
            .flat_map(|r| r.bytes().map(|c| (c == b'#') as i32));
        unsafe {
            MAP_W = rows[0].len();
            MAP_H = rows.len();
            WORLD_MAP_VEC = Some(cells.collect());
            CEILING_MAP_VEC = Some(vec![0; rows.len() * rows[0].len()]);
            SPRITES = None;
            (POS_X, POS_Y) = (x, y);
            (DIR_X, DIR_Y, PLANE_X, PLANE_Y) = (-1.0, 0.0, 0.0, 0.66);
            (JUMP_OFFSET, JUMP_VY) = (0.0, 0.0);
        }
    }

    fn frame() -> Vec<u8> {
        render_scene();
        unsafe { FRAMEBUFFER.to_vec() }
    }

    fn pixel(fb: &[u8], x: usize, y: usize) -> [u8; 3] {
        let i = (y * WIDTH + x) * 4;
        [fb[i], fb[i + 1], fb[i + 2]]
    }

    type Alloc = fn(usize, usize) -> *mut u8;
    type Finish = fn(usize, usize);

    /// Upload a texture the way the web page does. `colour` gives the RGBA of each pixel.
    fn upload(
        alloc: Alloc,
        finish: Finish,
        w: usize,
        h: usize,
        colour: impl Fn(usize, usize) -> [u8; 4],
    ) {
        let px: Vec<u8> = (0..w * h).flat_map(|i| colour(i % w, i / w)).collect();
        unsafe { std::ptr::copy_nonoverlapping(px.as_ptr(), alloc(w, h), px.len()) };
        finish(w, h);
    }

    fn sprite_texture(w: usize, h: usize, colour: impl Fn(usize, usize) -> [u8; 4]) {
        upload(alloc_sprite_texture, set_sprite_texture_size, w, h, colour);
    }

    fn white_sprite_texture() {
        sprite_texture(8, 1, |_, _| [255; 4]);
    }

    /// Black and white squares of one texel, the hardest pattern to shrink
    fn checks(x: usize, y: usize) -> [u8; 4] {
        [[0, 0, 0, 255], [255; 4]][(x + y) % 2]
    }

    /// Difference between the brightest and the darkest of these pixels
    fn spread(pixels: impl Iterator<Item = [u8; 3]>) -> u8 {
        let (min, max) = pixels.fold((255, 0), |(min, max), p| (p[0].min(min), p[0].max(max)));
        max - min
    }

    #[test]
    fn far_textures_are_smooth() {
        let _guard = lock();
        upload(alloc_wall_texture, set_wall_texture_size, 256, 256, checks);
        upload(
            alloc_floor_texture,
            set_floor_texture_size,
            256,
            256,
            checks,
        );
        load(
            &["#######", "#.....#", "#.....#", "#.....#", "#######"],
            5.5,
            2.5,
        );
        let fb = frame();
        unsafe { WALL_TEX = Texture::new() };
        // the end wall is 4.5 away, so a pixel covers about three texels
        let wall = (WIDTH / 2 - 20..WIDTH / 2 + 20)
            .flat_map(|x| (HEIGHT / 2 - 20..HEIGHT / 2 + 20).map(move |y| (x, y)));
        let wall = spread(wall.map(|(x, y)| pixel(&fb, x, y)));
        assert!(wall < 30, "wall pixels differ by {wall}");
        // floor row about 3 cells away
        let row = HEIGHT / 2 + HEIGHT / 6;
        let floor = spread((WIDTH / 2 - 40..WIDTH / 2 + 40).map(|x| pixel(&fb, x, row)));
        assert!(floor < 30, "floor pixels differ by {floor}");
    }

    #[test]
    fn slanted_wall_edges_are_blended() {
        let _guard = lock();
        upload(alloc_wall_texture, set_wall_texture_size, 1, 1, |_, _| {
            [255; 4]
        });
        load(&["#######", "#.....#", "#######"], 5.5, 1.5);
        let fb = frame();
        unsafe { WALL_TEX = Texture::new() };
        // The side wall gets lower towards the middle of the screen. Its top edge is a run of steps
        // unless the pixels on it mix wall and sky.
        let mixed = (WIDTH / 4..WIDTH / 3)
            .filter(|&x| {
                let top = cast_column(x, HEIGHT as f32 / 2.0).top as usize;
                let [sky, edge, wall] = [top - 1, top, top + 1].map(|y| pixel(&fb, x, y)[2]);
                edge.abs_diff(sky) > 5 && edge.abs_diff(wall) > 5
            })
            .count();
        assert!(mixed > 20, "only {mixed} blended edge pixels");
    }

    #[test]
    fn walls_hide_sprites_behind_them() {
        let _guard = lock();
        white_sprite_texture();
        load(&["#######", "#..#..#", "#######"], 5.5, 1.5);
        let without = frame();
        add_sprite(1.5, 1.5, 0, 1.0, 0.0, 8, 0.8);
        assert!(frame() == without, "sprite is visible through the wall");
    }

    #[test]
    fn sprites_in_front_of_walls_are_drawn() {
        let _guard = lock();
        white_sprite_texture();
        load(&["#######", "#.....#", "#######"], 5.5, 1.5);
        let without = frame();
        add_sprite(1.5, 1.5, 0, 1.0, 0.0, 8, 0.8);
        assert!(frame() != without, "sprite in the open is not drawn");
    }

    #[test]
    fn lamps_hang_in_the_open_cell_they_face() {
        let _guard = lock();
        for seed in 1..200 {
            new_map(0, 0, seed);
            for s in unsafe { SPRITES.as_ref().unwrap() } {
                assert_eq!(
                    map_at(s.x as i32, s.y as i32),
                    0,
                    "seed {seed}: lamp inside a wall at {}, {}",
                    s.x,
                    s.y
                );
                let (wall_x, wall_y) = (s.x - s.orientation_x * 0.5, s.y - s.orientation_y * 0.5);
                assert_eq!(
                    map_at(wall_x as i32, wall_y as i32),
                    1,
                    "seed {seed}: lamp floats"
                );
            }
        }
    }

    #[test]
    fn player_can_move_after_the_map_changes() {
        let _guard = lock();
        for seed in 1..100 {
            unsafe { (POS_X, POS_Y) = (2.95, 2.95) };
            new_map(0, 0, seed);
            let start = (get_pos_x(), get_pos_y());
            let moved = (0..8).any(|_| {
                rotate_by(std::f32::consts::FRAC_PI_4);
                step(1.0, 0.0, 0.0, 0.0, 1.0 / 60.0);
                (get_pos_x(), get_pos_y()) != start
            });
            assert!(moved, "seed {seed}: player is stuck at {start:?}");
        }
    }

    #[test]
    fn any_requested_map_size_gives_a_playable_map() {
        let _guard = lock();
        for (w, h) in [(1, 1), (2, 9), (3, 3), (4, 4), (9, 1), (100_000, 100_000)] {
            for seed in 1..20 {
                new_map(w, h, seed);
                assert_eq!(
                    map_at(get_pos_x() as i32, get_pos_y() as i32),
                    0,
                    "{w}x{h} seed {seed}: player is inside a wall"
                );
            }
        }
    }

    #[test]
    fn player_is_not_boxed_in() {
        let _guard = lock();
        let mut boxed = vec![];
        for seed in 1..2000 {
            unsafe { (POS_X, POS_Y) = (2.5, 2.5) };
            new_map(0, 0, seed);
            let mut seen = vec![(get_pos_x() as i32, get_pos_y() as i32)];
            let mut i = 0;
            while i < seen.len() {
                let (x, y) = seen[i];
                for c in [(x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)] {
                    if map_at(c.0, c.1) == 0 && !seen.contains(&c) {
                        seen.push(c);
                    }
                }
                i += 1;
            }
            if seen.len() < 9 {
                boxed.push((seed, seen.len()));
            }
        }
        assert!(
            boxed.is_empty(),
            "{} boxed: {:?}",
            boxed.len(),
            &boxed[..boxed.len().min(10)]
        );
    }

    #[test]
    fn wall_bottom_does_not_wrap_to_the_texture_top() {
        let _guard = lock();
        load(&["#######", "#.....#", "#######"], 5.5, 1.5);
        // 1x4 texture: red top row, the rest green
        upload(alloc_wall_texture, set_wall_texture_size, 1, 4, |_, y| {
            [[255, 0, 0, 255], [0, 255, 0, 255]][y.min(1)]
        });
        let fb = frame();
        unsafe { WALL_TEX = Texture::new() };
        // lower half of the centre column: once the wall starts, no red
        let red: Vec<usize> = (HEIGHT / 2..HEIGHT)
            .filter(|&y| pixel(&fb, WIDTH / 2, y)[0] > pixel(&fb, WIDTH / 2, y)[1])
            .collect();
        assert!(
            red.is_empty(),
            "top texture row shows at screen rows {red:?}"
        );
    }

    #[test]
    fn sprite_without_rotation_frames_renders() {
        let _guard = lock();
        white_sprite_texture();
        load(&["#######", "#.....#", "#######"], 5.5, 1.5);
        add_sprite(1.5, 1.5, 0, 1.0, 0.0, 0, 0.8);
        frame();
    }

    #[test]
    fn sprite_touching_the_camera_does_not_fill_the_screen() {
        let _guard = lock();
        white_sprite_texture();
        load(&["#######", "#.....#", "#.....#", "#######"], 5.5, 1.5);
        let without = frame();
        add_sprite(5.45, 1.5, 0, 1.0, 0.0, 8, 0.8);
        assert!(frame() == without);
    }

    #[test]
    fn sprite_frames_do_not_bleed_into_each_other() {
        let _guard = lock();
        // 8 frames of 16x16: the front one is green, its neighbours are red
        sprite_texture(128, 16, |x, _| {
            [[0, 255, 0, 255], [255, 0, 0, 255]][(x / 16).min(1)]
        });
        load(&["#######", "#.....#", "#######"], 5.5, 1.5);
        add_sprite(1.5, 1.5, 0, 1.0, 0.0, 8, 0.8);
        let without_red = frame()
            .chunks(4)
            .all(|p| p[0] <= p[1].max(p[2]) || p[1] == p[2]);
        assert!(without_red, "the next frame shows at the edge");
    }

    /// Screen columns that one part of a wall sprite covers, with the other parts transparent.
    fn part_columns(part: usize) -> (f32, f32) {
        sprite_texture(96, 64, |x, _| [[0; 4], [255; 4]][(x / 32 == part) as usize]);
        let with = frame();
        let sprites = unsafe { SPRITES.take() };
        let without = frame();
        unsafe { SPRITES = sprites };
        let changed = |&x: &usize| (0..HEIGHT).any(|y| pixel(&with, x, y) != pixel(&without, x, y));
        let columns: Vec<usize> = (0..WIDTH).filter(changed).collect();
        (columns[0] as f32, *columns.last().unwrap() as f32)
    }

    #[test]
    fn wall_sprites_stay_on_the_wall_from_every_angle() {
        let _guard = lock();
        let room = [
            "#######", "#.....#", "#.....#", "#.....#", "#.....#", "#.....#", "#######",
        ];
        let (x, y) = (1.005, 3.5); // on the wall at x = 1, facing +x
        let column = |x: f32, y: f32| {
            let (right, forward) = to_camera(x, y);
            WIDTH as f32 / 2.0 * (1.0 + right / forward)
        };
        for degrees in [-80, -60, -30, -10, 0, 10, 30, 60, 80] {
            for distance in [0.8, 2.2] {
                let at = format!("{degrees} degrees, distance {distance}");
                let angle = (degrees as f32).to_radians();
                load(
                    &room,
                    x + distance * angle.cos(),
                    y + distance * angle.sin(),
                );
                rotate_by(angle);
                add_sprite(x, y, 0, 1.0, 0.0, WALL_SPRITE_FRAMES, 0.8);
                let width = 0.8 * 0.5 * 2.0 * PLANE_LEN * HEIGHT as f32 / WIDTH as f32;

                let (left, right) = part_columns(0);
                let edges = [column(x, y - width / 2.0), column(x, y + width / 2.0)];
                let plate = (edges[0].min(edges[1]), edges[0].max(edges[1]));
                assert!(
                    (left - plate.0).abs() < 3.0,
                    "{at}: plate starts at {left}, not {plate:?}"
                );
                assert!(
                    (right - plate.1).abs() < 3.0,
                    "{at}: plate ends at {right}, not {plate:?}"
                );

                if degrees != 0 {
                    let (left, right) = part_columns(1);
                    let root = if degrees < 0 { left } else { right };
                    let wall = column(x, y);
                    assert!(
                        (root - wall).abs() < 3.0,
                        "{at}: arm starts at {root}, wall at {wall}"
                    );
                }

                let (left, right) = part_columns(2);
                let axis = column(x + width * LANTERN_AXIS, y);
                assert!(
                    ((left + right) / 2.0 - axis).abs() < 3.0,
                    "{at}: lantern is off the arm"
                );
            }
        }
    }

    #[test]
    fn clock_seeds_differ() {
        assert_ne!(
            clock_seed(1_798_165_167_055.0),
            clock_seed(1_798_165_168_055.0)
        );
    }
}
