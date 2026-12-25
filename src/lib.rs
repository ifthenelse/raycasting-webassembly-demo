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

const WIDTH: usize = 320;
const HEIGHT: usize = 200;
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

// Legacy fixed-size fallback (small). We prefer dynamic vectors allocated at runtime.
const TEXTURE_MAX_SIZE: usize = 256 * 256 * 4; // 256x256 RGBA fallback

static mut WALL_TEX_BUF: [u8; TEXTURE_MAX_SIZE] = [0; TEXTURE_MAX_SIZE];
static mut WALL_TEX_W: usize = 64;
static mut WALL_TEX_H: usize = 64;
static mut FLOOR_TEX_BUF: [u8; TEXTURE_MAX_SIZE] = [0; TEXTURE_MAX_SIZE];
static mut FLOOR_TEX_W: usize = 64;
static mut FLOOR_TEX_H: usize = 64;
static mut SKY_TEX_BUF: [u8; TEXTURE_MAX_SIZE] = [0; TEXTURE_MAX_SIZE];
static mut SKY_TEX_W: usize = 0;
static mut SKY_TEX_H: usize = 0;
static mut CEILING_TEX_BUF: [u8; TEXTURE_MAX_SIZE] = [0; TEXTURE_MAX_SIZE];
static mut CEILING_TEX_W: usize = 64;
static mut CEILING_TEX_H: usize = 64;

// Dynamically allocated texture storages (used when JS requests larger textures)
static mut WALL_TEX_VEC: Option<Vec<u8>> = None;
static mut FLOOR_TEX_VEC: Option<Vec<u8>> = None;
static mut SKY_TEX_VEC: Option<Vec<u8>> = None;
static mut CEILING_TEX_VEC: Option<Vec<u8>> = None;

// Sprite texture storage
static mut SPRITE_TEX_BUF: [u8; TEXTURE_MAX_SIZE] = [0; TEXTURE_MAX_SIZE];
static mut SPRITE_TEX_W: usize = 0;
static mut SPRITE_TEX_H: usize = 0;
static mut SPRITE_TEX_VEC: Option<Vec<u8>> = None;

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
    frame_width: f32, // width of each frame in texture coordinates (e.g., 1.0/8.0 for 8 frames)
    height: f32, // sprite height in world units
}

static mut SPRITES: Option<Vec<Sprite>> = None;

// Wall-mounted sprites have three views, drawn with the wall on the left: side, three-quarter,
// front. The renderer mirrors them when the wall is on the right.
const WALL_SPRITE_FRAMES: u32 = 3;

/// Frame and mirroring of a wall sprite seen at `angle` (0..2π) from the direction it faces.
fn wall_sprite_view(angle: f32) -> (u32, bool) {
    use std::f32::consts::{FRAC_PI_4, PI};
    let mirrored = angle < PI;
    let from_front = if mirrored { angle } else { 2.0 * PI - angle };
    let steps = (from_front / FRAC_PI_4).round() as u32; // 0 = front, 1 = 45°, 2 or more = side
    (2 - steps.min(2), mirrored)
}

// Player state
static mut POS_X: f32 = 2.5;
static mut POS_Y: f32 = 2.5;
static mut DIR_X: f32 = -1.0;
static mut DIR_Y: f32 = 0.0;
static mut PLANE_X: f32 = 0.0;
static mut PLANE_Y: f32 = 0.66;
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

fn put_pixel(x: i32, y: i32, r: u8, g: u8, b: u8) {
    if x < 0 || y < 0 || x >= WIDTH as i32 || y >= HEIGHT as i32 {
        return;
    }
    let idx = ((y as usize) * WIDTH + (x as usize)) * 4;
    unsafe {
        FRAMEBUFFER[idx] = r;
        FRAMEBUFFER[idx + 1] = g;
        FRAMEBUFFER[idx + 2] = b;
        FRAMEBUFFER[idx + 3] = 255;
    }
}

fn sample_bilinear(tex: &[u8], tex_w: usize, tex_h: usize, u: f32, v: f32) -> (u8, u8, u8) {
    if tex.is_empty() || tex_w == 0 || tex_h == 0 {
        return (100, 100, 100);
    }
    // clamp, not fract: 1.0 is the last texel, and wrapping it would show the opposite edge
    let u = u.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let fx = u * (tex_w as f32 - 1.0).max(0.0);
    let fy = v * (tex_h as f32 - 1.0).max(0.0);
    let x0 = (fx.floor() as usize).min(tex_w.saturating_sub(1));
    let y0 = (fy.floor() as usize).min(tex_h.saturating_sub(1));
    let dx = (fx - fx.floor()).clamp(0.0, 1.0);
    let dy = (fy - fy.floor()).clamp(0.0, 1.0);
    let x1 = (x0 + 1).min(tex_w.saturating_sub(1));
    let y1 = (y0 + 1).min(tex_h.saturating_sub(1));

    let i00 = (y0 * tex_w + x0) * 4;
    let i10 = (y0 * tex_w + x1) * 4;
    let i01 = (y1 * tex_w + x0) * 4;
    let i11 = (y1 * tex_w + x1) * 4;

    // Safely access texture data with bounds checking
    if i11 + 2 >= tex.len() {
        return (100, 100, 100);
    }

    let s00r = tex[i00] as f32;
    let s00g = tex[i00 + 1] as f32;
    let s00b = tex[i00 + 2] as f32;
    let s10r = tex[i10] as f32;
    let s10g = tex[i10 + 1] as f32;
    let s10b = tex[i10 + 2] as f32;
    let s01r = tex[i01] as f32;
    let s01g = tex[i01 + 1] as f32;
    let s01b = tex[i01 + 2] as f32;
    let s11r = tex[i11] as f32;
    let s11g = tex[i11 + 1] as f32;
    let s11b = tex[i11 + 2] as f32;

    let r = s00r * (1.0 - dx) * (1.0 - dy)
        + s10r * dx * (1.0 - dy)
        + s01r * (1.0 - dx) * dy
        + s11r * dx * dy;
    let g = s00g * (1.0 - dx) * (1.0 - dy)
        + s10g * dx * (1.0 - dy)
        + s01g * (1.0 - dx) * dy
        + s11g * dx * dy;
    let b = s00b * (1.0 - dx) * (1.0 - dy)
        + s10b * dx * (1.0 - dy)
        + s01b * (1.0 - dx) * dy
        + s11b * dx * dy;

    (
        (r.min(255.0) as u8),
        (g.min(255.0) as u8),
        (b.min(255.0) as u8),
    )
}

fn apply_shade(r: u8, g: u8, b: u8, shade: f32) -> (u8, u8, u8) {
    let s = shade.clamp(0.0, 1.0);
    (
        (((r as f32) * s) as u8),
        (((g as f32) * s) as u8),
        (((b as f32) * s) as u8),
    )
}

fn render_scene() {
    // pixels per meter: scale physical jump height to screen offset
    let jump_px_scale: f32 = 50.0;
    // Camera center determined by CAMERA_HEIGHT_FACTOR (0.0..1.0)
    let base_center: f32 = (HEIGHT as f32) * unsafe { CAMERA_HEIGHT_FACTOR };
    let center: f32 = base_center + unsafe { JUMP_OFFSET * jump_px_scale };

    // store per-column wall bottom (draw_end) so floor rendering can be clipped to walls
    // store per-column wall top (draw_start) so ceiling rendering can be clipped to walls
    let mut draw_ends: Vec<i32> = vec![HEIGHT as i32; WIDTH];
    let mut draw_starts: Vec<i32> = vec![0; WIDTH];
    // per-column wall distance, so walls hide the sprites behind them
    let mut wall_dists: Vec<f32> = vec![f32::INFINITY; WIDTH];

    let (pos_x, pos_y, dir_x, dir_y, plane_x, plane_y) =
        unsafe { (POS_X, POS_Y, DIR_X, DIR_Y, PLANE_X, PLANE_Y) };

    // Fill sky + floor base. For sky pixels we sample the sky texture (if provided)
    // using the ray direction to compute a horizontal wrap (longitude) and the
    // vertical position as latitude.
    for y in 0..HEIGHT as i32 {
        let sky = (y as f32) < center;
        for x in 0..WIDTH as i32 {
            if sky {
                // compute ray for this column
                let camera_x = 2.0 * x as f32 / WIDTH as f32 - 1.0;
                let ray_dir_x = dir_x + plane_x * camera_x;
                let ray_dir_y = dir_y + plane_y * camera_x;

                // convert direction to [0,1] horizontal coordinate
                let angle = ray_dir_y.atan2(ray_dir_x);
                let mut u = angle / (2.0 * std::f32::consts::PI) + 0.5;
                if !u.is_finite() {
                    u = 0.0;
                }
                // vertical mapping: map screen Y to texture V (0..1)
                // Use base_center (without jump offset) to maintain consistent sky proportions
                // when jumping. This keeps the sky texture from stretching during jump.
                let mut v = (y as f32 / base_center).clamp(0.0, 1.0);
                if !v.is_finite() {
                    v = 0.0;
                }

                unsafe {
                    let sky_slice: &[u8] = if let Some(ref v) = SKY_TEX_VEC {
                        &v[..]
                    } else {
                        &SKY_TEX_BUF[..]
                    };
                    if SKY_TEX_W > 0 && SKY_TEX_H > 0 && !sky_slice.is_empty() {
                        let (r, g, b) = sample_bilinear(sky_slice, SKY_TEX_W, SKY_TEX_H, u, v);
                        put_pixel(x, y, r, g, b);
                    } else {
                        put_pixel(x, y, 80, 120, 200);
                    }
                }
            } else {
                put_pixel(x, y, 60, 60, 60);
            }
        }
    }

    // Render walls
    for x in 0..WIDTH as i32 {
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

        let mut hit = false;
        let mut side = 0;

        while !hit {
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
                hit = true;
            }
        }

        let perp_wall_dist = if side == 0 {
            (map_x as f32 - pos_x + (1 - step_x) as f32 / 2.0) / ray_dir_x
        } else {
            (map_y as f32 - pos_y + (1 - step_y) as f32 / 2.0) / ray_dir_y
        };

        let line_height = (HEIGHT as f32 / perp_wall_dist) as i32;

        let mut draw_start = -line_height / 2 + center as i32;
        if draw_start < 0 {
            draw_start = 0;
        }
        let mut draw_end = line_height / 2 + center as i32;
        if draw_end >= HEIGHT as i32 {
            draw_end = HEIGHT as i32 - 1;
        }

        // Compute wall X (horizontal texture coordinate)
        // This is the exact coordinate where the ray hits the wall
        let wall_x = if side == 0 {
            // Hit vertical wall - use Y coordinate of intersection
            pos_y + perp_wall_dist * ray_dir_y
        } else {
            // Hit horizontal wall - use X coordinate of intersection
            pos_x + perp_wall_dist * ray_dir_x
        };
        let wall_x = wall_x - wall_x.floor();

        // Use wall_x directly without flipping - the fractional position
        // already gives us the correct texture coordinate
        let tex_u = wall_x;

        let shade = (255.0 / (1.0 + perp_wall_dist * 0.3)).min(255.0);
        let shade = if side == 1 { shade * 0.7 } else { shade };
        let shade = shade / 255.0;

        unsafe {
            for y in draw_start..=draw_end {
                // Calculate the exact position in the wall texture
                // Map from screen space to texture space accounting for clipping
                let d = y - center as i32; // distance from horizon to current pixel
                let tex_y_pos = (d - (-line_height / 2)) as f32 / line_height as f32;
                let tex_v = tex_y_pos.clamp(0.0, 1.0);

                let wall_slice: &[u8] = if let Some(ref v) = WALL_TEX_VEC {
                    &v[..]
                } else {
                    &WALL_TEX_BUF[..]
                };
                let (r, g, b) = sample_bilinear(wall_slice, WALL_TEX_W, WALL_TEX_H, tex_u, tex_v);
                let (r, g, b) = apply_shade(r, g, b, shade);
                put_pixel(x, y, r, g, b);
            }
        }
        // record wall top and bottom for this column to prevent floor/ceiling overdrawing
        if x >= 0 && (x as usize) < WIDTH {
            draw_ends[x as usize] = draw_end;
            draw_starts[x as usize] = draw_start;
            wall_dists[x as usize] = perp_wall_dist;
        }
    }

    // Render floor with perspective-correct casting
    let ray_dir_x0 = dir_x - plane_x;
    let ray_dir_y0 = dir_y - plane_y;
    let ray_dir_x1 = dir_x + plane_x;
    let ray_dir_y1 = dir_y + plane_y;

    let start_y = (center as i32 + 1).max(0);
    for y in start_y..HEIGHT as i32 {
        let p = (y as f32) - center;
        if p == 0.0 {
            continue;
        }
        let row_distance = (0.5 * HEIGHT as f32) / p;

        let floor_step_x = row_distance * (ray_dir_x1 - ray_dir_x0) / WIDTH as f32;
        let floor_step_y = row_distance * (ray_dir_y1 - ray_dir_y0) / WIDTH as f32;

        let mut floor_x = pos_x + row_distance * ray_dir_x0;
        let mut floor_y = pos_y + row_distance * ray_dir_y0;

        let shade = (255.0 / (1.0 + row_distance * 0.15)).min(255.0) / 255.0;

        unsafe {
            for x in 0..WIDTH as i32 {
                let fx = floor_x - floor_x.floor();
                let fy = floor_y - floor_y.floor();
                // skip floor pixels that are behind a wall drawn for this column
                if y <= draw_ends[x as usize] {
                    floor_x += floor_step_x;
                    floor_y += floor_step_y;
                    continue;
                }
                let floor_slice: &[u8] = if let Some(ref v) = FLOOR_TEX_VEC {
                    &v[..]
                } else {
                    &FLOOR_TEX_BUF[..]
                };
                let (r, g, b) = sample_bilinear(floor_slice, FLOOR_TEX_W, FLOOR_TEX_H, fx, fy);
                let (r, g, b) = apply_shade(r, g, b, shade);
                put_pixel(x, y, r, g, b);
                floor_x += floor_step_x;
                floor_y += floor_step_y;
            }
        }
    }

    // Render ceiling with perspective-correct casting
    // Mirrors floor rendering but for rows above the camera horizon
    let end_y = (center as i32).max(0);
    for y in (0..end_y).rev() {
        let p = center - (y as f32);
        if p <= 0.0 {
            continue;
        }
        let row_distance = (0.5 * HEIGHT as f32) / p;

        let ceiling_step_x = row_distance * (ray_dir_x1 - ray_dir_x0) / WIDTH as f32;
        let ceiling_step_y = row_distance * (ray_dir_y1 - ray_dir_y0) / WIDTH as f32;

        let mut ceiling_x = pos_x + row_distance * ray_dir_x0;
        let mut ceiling_y = pos_y + row_distance * ray_dir_y0;

        let shade = (255.0 / (1.0 + row_distance * 0.15)).min(255.0) / 255.0;

        unsafe {
            for x in 0..WIDTH as i32 {
                let cx = ceiling_x - ceiling_x.floor();
                let cy = ceiling_y - ceiling_y.floor();
                // Check if current position has a ceiling above it
                let ceil_x = ceiling_x as i32;
                let ceil_y = ceiling_y as i32;
                // Only draw ceiling if:
                // 1. The current map cell has a ceiling
                // 2. The current row is not blocked by a wall (above the wall's top)
                if has_ceiling(ceil_x, ceil_y) && y < draw_starts[x as usize] {
                    let ceiling_slice: &[u8] = if let Some(ref v) = CEILING_TEX_VEC {
                        &v[..]
                    } else {
                        &CEILING_TEX_BUF[..]
                    };
                    if CEILING_TEX_W > 0 && CEILING_TEX_H > 0 && !ceiling_slice.is_empty() {
                        let (r, g, b) =
                            sample_bilinear(ceiling_slice, CEILING_TEX_W, CEILING_TEX_H, cx, cy);
                        let (r, g, b) = apply_shade(r, g, b, shade);
                        put_pixel(x, y, r, g, b);
                    }
                }
                ceiling_x += ceiling_step_x;
                ceiling_y += ceiling_step_y;
            }
        }
    }

    // Render sprites
    render_sprites(
        center,
        &wall_dists,
        pos_x,
        pos_y,
        dir_x,
        dir_y,
        plane_x,
        plane_y,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_sprites(
    center: f32,
    wall_dists: &[f32],
    pos_x: f32,
    pos_y: f32,
    dir_x: f32,
    dir_y: f32,
    plane_x: f32,
    plane_y: f32,
) {
    unsafe {
        let sprites = match SPRITES {
            Some(ref s) => s,
            None => return,
        };

        if sprites.is_empty() {
            return;
        }

        // Calculate sprite distances and create sorted indices
        let mut sprite_order: Vec<(usize, f32)> = sprites
            .iter()
            .enumerate()
            .map(|(i, sprite)| {
                let dx = sprite.x - pos_x;
                let dy = sprite.y - pos_y;
                let dist = dx * dx + dy * dy;
                (i, dist)
            })
            .collect();

        // Sort by distance (far to near) for painter's algorithm
        sprite_order.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        // Get sprite texture
        let sprite_slice: &[u8] = if let Some(ref v) = SPRITE_TEX_VEC {
            &v[..]
        } else {
            &SPRITE_TEX_BUF[..]
        };

        if SPRITE_TEX_W == 0 || SPRITE_TEX_H == 0 || sprite_slice.is_empty() {
            return;
        }

        // Render each sprite
        for (sprite_idx, _) in sprite_order {
            let sprite = &sprites[sprite_idx];

            // Translate sprite position to relative coordinates
            let sprite_x = sprite.x - pos_x;
            let sprite_y = sprite.y - pos_y;

            // Transform to camera space
            // inv_det is the inverse of the camera matrix determinant
            let inv_det = 1.0 / (plane_x * dir_y - dir_x * plane_y);

            let transform_x = inv_det * (dir_y * sprite_x - dir_x * sprite_y);
            let transform_y = inv_det * (-plane_y * sprite_x + plane_x * sprite_y);

            // Skip sprites behind the camera, or so close that they would be scaled without limit
            if transform_y <= 0.1 {
                continue;
            }

            // Calculate which frame to show based on viewing angle
            // Get the angle from sprite to player
            let to_player_x = -sprite_x;
            let to_player_y = -sprite_y;
            let to_player_len = (to_player_x * to_player_x + to_player_y * to_player_y).sqrt();

            if to_player_len < 0.001 {
                continue; // Too close to determine angle
            }

            let to_player_norm_x = to_player_x / to_player_len;
            let to_player_norm_y = to_player_y / to_player_len;

            // Calculate angle between sprite orientation and view direction
            // Using atan2 to get angle from sprite's perspective
            let sprite_angle = sprite.orientation_y.atan2(sprite.orientation_x);
            let view_angle = to_player_norm_y.atan2(to_player_norm_x);

            // Get relative angle (how much the view is rotated from sprite's front)
            let mut relative_angle = view_angle - sprite_angle;

            // Normalize to [0, 2π)
            while relative_angle < 0.0 {
                relative_angle += 2.0 * std::f32::consts::PI;
            }
            while relative_angle >= 2.0 * std::f32::consts::PI {
                relative_angle -= 2.0 * std::f32::consts::PI;
            }

            // Map angle to frame index
            let (frame_index, mirrored) = if sprite.num_frames == WALL_SPRITE_FRAMES {
                wall_sprite_view(relative_angle)
            } else {
                // Frame 0 = front (sprite facing you)
                // Frames progress clockwise around the sprite
                let angle_per_frame = 2.0 * std::f32::consts::PI / sprite.num_frames as f32;
                let frame = (relative_angle + angle_per_frame * 0.5) / angle_per_frame;
                (frame as u32 % sprite.num_frames, false)
            };

            // Calculate sprite screen position
            let sprite_screen_x = ((WIDTH as f32) / 2.0) * (1.0 + transform_x / transform_y);

            // Calculate sprite height on screen
            let sprite_height = ((HEIGHT as f32) / transform_y).abs() * sprite.height;

            // Calculate draw boundaries
            let draw_start_y = (-sprite_height / 2.0 + center) as i32;
            let draw_end_y = (sprite_height / 2.0 + center) as i32;

            // Calculate sprite width from the shape of one atlas frame
            let frame_aspect = SPRITE_TEX_W as f32 * sprite.frame_width / SPRITE_TEX_H as f32;
            let sprite_width = sprite_height * frame_aspect;
            let draw_start_x = (-sprite_width / 2.0 + sprite_screen_x) as i32;
            let draw_end_x = (sprite_width / 2.0 + sprite_screen_x) as i32;

            // Calculate texture coordinates for this frame
            let frame_u_start = frame_index as f32 * sprite.frame_width;

            // Shade based on distance
            let shade = (255.0 / (1.0 + transform_y * 0.3)).min(255.0) / 255.0;

            // Draw the sprite column by column
            for stripe in draw_start_x..draw_end_x {
                // Skip if outside screen bounds
                if stripe < 0 || stripe >= WIDTH as i32 {
                    continue;
                }

                // Only draw the columns where the sprite is in front of the wall
                if transform_y < wall_dists[stripe as usize] {
                    // Calculate texture X coordinate within the frame
                    let tex_x = ((stripe - draw_start_x) as f32 / sprite_width).clamp(0.0, 1.0);
                    let tex_x = if mirrored { 1.0 - tex_x } else { tex_x };
                    let u = frame_u_start + tex_x * sprite.frame_width;

                    // Draw sprite column
                    for y in draw_start_y.max(0)..=draw_end_y.min(HEIGHT as i32 - 1) {
                        // Calculate texture Y coordinate
                        let tex_y = ((y - draw_start_y) as f32 / sprite_height).clamp(0.0, 1.0);

                        // Sample sprite texture
                        // V coordinate depends on sprite_type (which row in atlas)
                        let v = tex_y; // For single-row atlases

                        let (r, g, b) =
                            sample_bilinear(sprite_slice, SPRITE_TEX_W, SPRITE_TEX_H, u, v);

                        // Check for transparency (assuming black = transparent, or you can check alpha)
                        // For RGBA textures, you might want to check the alpha channel
                        // For now, we'll use a simple luminance threshold
                        if r > 10 || g > 10 || b > 10 {
                            let (r, g, b) = apply_shade(r, g, b, shade);
                            put_pixel(stripe, y, r, g, b);
                        }
                    }
                }
            }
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
    #[allow(static_mut_refs)]
    unsafe {
        if let Some(ref mut v) = WALL_TEX_VEC {
            v.as_mut_ptr()
        } else {
            WALL_TEX_BUF.as_mut_ptr()
        }
    }
}

#[wasm_bindgen]
pub fn set_wall_texture_size(w: usize, h: usize) {
    unsafe {
        WALL_TEX_W = w;
        WALL_TEX_H = h;
    }
}

#[wasm_bindgen]
pub fn get_floor_texture_ptr() -> *mut u8 {
    #[allow(static_mut_refs)]
    unsafe {
        if let Some(ref mut v) = FLOOR_TEX_VEC {
            v.as_mut_ptr()
        } else {
            FLOOR_TEX_BUF.as_mut_ptr()
        }
    }
}

#[wasm_bindgen]
pub fn alloc_wall_texture(w: usize, h: usize) -> *mut u8 {
    let bytes = match w.checked_mul(h).and_then(|p| p.checked_mul(4)) {
        Some(b) => b,
        None => return std::ptr::null_mut(),
    };
    unsafe {
        // allocate and zero-initialize
        WALL_TEX_VEC = Some(vec![0u8; bytes]);
        WALL_TEX_W = w;
        WALL_TEX_H = h;
        WALL_TEX_VEC.as_mut().unwrap().as_mut_ptr()
    }
}

#[wasm_bindgen]
pub fn alloc_floor_texture(w: usize, h: usize) -> *mut u8 {
    let bytes = match w.checked_mul(h).and_then(|p| p.checked_mul(4)) {
        Some(b) => b,
        None => return std::ptr::null_mut(),
    };
    unsafe {
        FLOOR_TEX_VEC = Some(vec![0u8; bytes]);
        FLOOR_TEX_W = w;
        FLOOR_TEX_H = h;
        FLOOR_TEX_VEC.as_mut().unwrap().as_mut_ptr()
    }
}

#[wasm_bindgen]
pub fn set_floor_texture_size(w: usize, h: usize) {
    unsafe {
        FLOOR_TEX_W = w;
        FLOOR_TEX_H = h;
    }
}

#[wasm_bindgen]
pub fn get_sky_texture_ptr() -> *mut u8 {
    #[allow(static_mut_refs)]
    unsafe {
        if let Some(ref mut v) = SKY_TEX_VEC {
            v.as_mut_ptr()
        } else {
            SKY_TEX_BUF.as_mut_ptr()
        }
    }
}

#[wasm_bindgen]
pub fn alloc_sky_texture(w: usize, h: usize) -> *mut u8 {
    let bytes = match w.checked_mul(h).and_then(|p| p.checked_mul(4)) {
        Some(b) => b,
        None => return std::ptr::null_mut(),
    };
    unsafe {
        SKY_TEX_VEC = Some(vec![0u8; bytes]);
        SKY_TEX_W = w;
        SKY_TEX_H = h;
        SKY_TEX_VEC.as_mut().unwrap().as_mut_ptr()
    }
}

#[wasm_bindgen]
pub fn set_sky_texture_size(w: usize, h: usize) {
    unsafe {
        SKY_TEX_W = w;
        SKY_TEX_H = h;
    }
}

#[wasm_bindgen]
pub fn get_ceiling_texture_ptr() -> *mut u8 {
    #[allow(static_mut_refs)]
    unsafe {
        if let Some(ref mut v) = CEILING_TEX_VEC {
            v.as_mut_ptr()
        } else {
            CEILING_TEX_BUF.as_mut_ptr()
        }
    }
}

#[wasm_bindgen]
pub fn alloc_ceiling_texture(w: usize, h: usize) -> *mut u8 {
    let bytes = match w.checked_mul(h).and_then(|p| p.checked_mul(4)) {
        Some(b) => b,
        None => return std::ptr::null_mut(),
    };
    unsafe {
        CEILING_TEX_VEC = Some(vec![0u8; bytes]);
        CEILING_TEX_W = w;
        CEILING_TEX_H = h;
        CEILING_TEX_VEC.as_mut().unwrap().as_mut_ptr()
    }
}

#[wasm_bindgen]
pub fn set_ceiling_texture_size(w: usize, h: usize) {
    unsafe {
        CEILING_TEX_W = w;
        CEILING_TEX_H = h;
    }
}

#[wasm_bindgen]
pub fn alloc_sprite_texture(w: usize, h: usize) -> *mut u8 {
    let bytes = match w.checked_mul(h).and_then(|p| p.checked_mul(4)) {
        Some(b) => b,
        None => return std::ptr::null_mut(),
    };
    unsafe {
        SPRITE_TEX_VEC = Some(vec![0u8; bytes]);
        SPRITE_TEX_W = w;
        SPRITE_TEX_H = h;
        SPRITE_TEX_VEC.as_mut().unwrap().as_mut_ptr()
    }
}

#[wasm_bindgen]
pub fn set_sprite_texture_size(w: usize, h: usize) {
    unsafe {
        SPRITE_TEX_W = w;
        SPRITE_TEX_H = h;
    }
}

#[wasm_bindgen]
pub fn get_sprite_texture_ptr() -> *mut u8 {
    #[allow(static_mut_refs)]
    unsafe {
        if let Some(ref mut v) = SPRITE_TEX_VEC {
            v.as_mut_ptr()
        } else {
            SPRITE_TEX_BUF.as_mut_ptr()
        }
    }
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
        let frame_width = 1.0 / num_frames as f32;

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
                frame_width,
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
                            // 0.5 reaches the wall face, 0.2 more is the reach of the lamp arm
                            add_sprite(
                                x as f32 + 0.5 + dx * 0.7,
                                y as f32 + 0.5 + dy * 0.7,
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
        PLANE_Y = 0.66;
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

    fn white_sprite_texture() {
        alloc_sprite_texture(8, 1);
        unsafe { SPRITE_TEX_VEC = Some(vec![255; 8 * 4]) };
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
        unsafe {
            WALL_TEX_VEC = Some(
                [
                    [255, 0, 0, 255],
                    [0, 255, 0, 255],
                    [0, 255, 0, 255],
                    [0, 255, 0, 255],
                ]
                .concat(),
            );
        }
        set_wall_texture_size(1, 4);
        let fb = frame();
        unsafe { WALL_TEX_VEC = None };
        set_wall_texture_size(64, 64);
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
    fn wall_sprites_show_the_side_the_player_sees() {
        let _guard = lock();
        // One colour per half frame. Red is the side facing the wall, green faces the room.
        alloc_sprite_texture(120, 40);
        let (red, green) = ([255, 0, 0, 255], [0, 255, 0, 255]);
        let (blue, white) = ([0, 0, 255, 255], [255, 255, 255, 255]);
        let row = [red, green, blue, blue, white, white]
            .map(|c| c.repeat(20))
            .concat();
        unsafe { SPRITE_TEX_VEC = Some(row.repeat(40)) };
        let room = ["#######", "#.....#", "#.....#", "#.....#", "#######"];
        // Colours left and right of the middle of a sprite at (2.5, 2.5), seen from x = 5.5
        let view = |facing_x: f32, facing_y: f32| {
            load(&room, 5.5, 2.5);
            add_sprite(2.5, 2.5, 0, facing_x, facing_y, WALL_SPRITE_FRAMES, 0.8);
            let fb = frame();
            [-10, 10]
                .map(|dx| pixel(&fb, (WIDTH as i32 / 2 + dx) as usize, HEIGHT / 2).map(|c| c > 60))
        };
        let (red, green) = ([true, false, false], [false, true, false]);
        let (blue, white) = ([false, false, true], [true, true, true]);
        assert_eq!(view(1.0, 0.0), [white, white], "front");
        assert_eq!(view(1.0, 1.0), [blue, blue], "three-quarter");
        // Facing -x, the player has +y on the right: a lamp facing +y has its wall on the left
        assert_eq!(view(0.0, 1.0), [red, green], "wall on the left");
        assert_eq!(view(0.0, -1.0), [green, red], "wall on the right");
    }

    #[test]
    fn clock_seeds_differ() {
        assert_ne!(
            clock_seed(1_798_165_167_055.0),
            clock_seed(1_798_165_168_055.0)
        );
    }
}
