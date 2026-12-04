#![no_std]

extern crate alloc;

mod tiles;

use alloc::vec::Vec;

fn checker(pixels: &[core::sync::atomic::AtomicU32], width: usize) {
    pixels.iter().enumerate().for_each(|(index, pixel)| {
        pixel.store(
            if (index % width / 48 + index / width / 48) % 2 == 0 {
                0xFFFF_FFFF
            } else {
                0xFFE6_E6E6
            },
            core::sync::atomic::Ordering::Relaxed,
        )
    });
}

pub fn boot(
    pixels: &[core::sync::atomic::AtomicU32],
    width: usize,
    present: impl Fn(),
    halt: impl Fn() -> bool,
) {
    checker(pixels, width);
    present();
    while halt() {}
}

fn draw(
    pixels: &[core::sync::atomic::AtomicU32],
    width: usize,
    (image_width, data): (usize, &[u32]),
    (left, top, draw_width, draw_height): (usize, usize, usize, usize),
    (from_x, from_y, from_width, from_height): (usize, usize, usize, usize),
) {
    (0..draw_height).for_each(|row| {
        (0..draw_width).for_each(|column| {
            for source in [
                data[(from_y + row * from_height / draw_height) * image_width
                    + from_x
                    + column * from_width / draw_width],
            ] {
                pixels
                    .get((top + row) * width + left + column)
                    .iter()
                    .for_each(|pixel| {
                        for (alpha, below) in [(
                            source >> 24,
                            pixel.load(core::sync::atomic::Ordering::Relaxed),
                        )] {
                            pixel.store(
                                (0..3).fold(0xFF00_0000, |mixed, shift| {
                                    mixed
                                        | ((((source >> (8 * shift) & 255) * alpha
                                            + (below >> (8 * shift) & 255) * (255 - alpha))
                                            / 255)
                                            << (8 * shift))
                                }),
                                core::sync::atomic::Ordering::Relaxed,
                            )
                        }
                    })
            }
        })
    })
}

fn usable(image: &(usize, usize, &[u32])) -> bool {
    image.0 > 0 && image.1 > 0 && image.2.len() >= image.0 * image.1
}

fn hash(seed: u64, x: usize, y: usize) -> u64 {
    [seed ^ (x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (y as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F)]
        .map(|mixed| (mixed ^ mixed >> 32).wrapping_mul(0xFF51_AFD7_ED55_8CCD))
        .map(|mixed| (mixed ^ mixed >> 29).wrapping_mul(0xC4CE_B9FE_1A85_EC53) >> 33)[0]
}

fn smooth(t: usize) -> usize {
    t * t * (768 - 2 * t) / 65536
}

fn lerp(a: usize, b: usize, t: usize) -> usize {
    (a * (256 - t) + b * t) / 256
}

fn corner(seed: u64, x: usize, y: usize) -> usize {
    hash(seed, x, y) as usize & 1023
}

fn noise(seed: u64, x: usize, y: usize, cell: usize) -> usize {
    [(x / cell, y / cell, smooth(x % cell * 256 / cell), smooth(y % cell * 256 / cell))].map(|(column, row, across, down)| {
        lerp(
            lerp(corner(seed, column, row), corner(seed, column + 1, row), across),
            lerp(corner(seed, column, row + 1), corner(seed, column + 1, row + 1), across),
            down,
        )
    })[0]
}

fn fbm(seed: u64, salt: u64, x: usize, y: usize, cell: usize) -> usize {
    (noise(seed.wrapping_add(salt), x, y, cell) * 4
        + noise(seed.wrapping_add(salt + 100), x, y, cell / 2) * 2
        + noise(seed.wrapping_add(salt + 200), x, y, cell / 4))
        / 7
}

fn surface(seed: u64, x: usize) -> usize {
    140 + fbm(seed, 3, x, 0, 1100) * 340 / 1024 + fbm(seed, 6, x, 0, 180) * 110 / 1024 + fbm(seed, 9, x, 0, 48) * 16 / 1024
}

fn desert(seed: u64, x: usize) -> bool {
    noise(seed.wrapping_add(40), x, 0, 800) > 690
}

fn trunk(seed: u64, x: usize) -> usize {
    [hash(seed.wrapping_add(50), x, 0)].map(|roll| {
        if roll % 6 == 0
            && !desert(seed, x)
            && (1..=6).all(|back| x < back || hash(seed.wrapping_add(50), x - back, 0) % 6 != 0)
        {
            6 + (roll / 6 % 6) as usize
        } else {
            0
        }
    })[0]
}

fn tree(seed: u64, heights: &[usize], x: usize, y: usize) -> u8 {
    (x.saturating_sub(4)..=(x + 4).min(heights.len() - 1))
        .filter_map(|column| {
            Some(trunk(seed, column))
                .filter(|&height| height > 0)
                .map(|height| (column, heights[column] - height))
        })
        .find_map(|(column, top)| {
            if column.abs_diff(x).pow(2) * 9 + (y + 1).abs_diff(top).pow(2) * 16 <= 144 {
                Some(12)
            } else if column == x && y >= top {
                Some(8)
            } else {
                None
            }
        })
        .unwrap_or(0)
}

fn ground(seed: u64, rows: usize, x: usize, y: usize, depth: usize) -> u8 {
    [(
        rows - y,
        depth > 28
            && (fbm(seed, 12, x, y, 150).abs_diff(512) < 12 + 10 * (rows - y < 260) as usize
                || fbm(seed, 13, x, y, 220) > 700 - 90 * (rows - y < 260) as usize),
    )]
    .map(|(floor, hollow)| {
        if hollow {
            if floor <= 150 {
                13
            } else if floor <= 330 {
                3
            } else if depth < 110 {
                1
            } else {
                2
            }
        } else if depth == 0 {
            if desert(seed, x) { 6 } else { 4 }
        } else if desert(seed, x) && depth < 36 + noise(seed.wrapping_add(41), x, 0, 24) / 16 {
            6
        } else if floor < 30 + fbm(seed, 24, x, y, 50) / 24 {
            13
        } else if depth + fbm(seed, 10, x, y, 56) / 3 < 340 || (depth < 1300 && fbm(seed, 11, x, y, 40) > 760) {
            if depth < 420 && noise(seed.wrapping_add(22), x, y, 24) > 880 { 7 } else { 5 }
        } else if depth > 40 && noise(seed.wrapping_add(20), x, y, 16) > 885 {
            10
        } else if depth > 140 && noise(seed.wrapping_add(21), x, y, 14) > 905 {
            11
        } else if depth < 500 && noise(seed.wrapping_add(22), x, y, 24) > 880 {
            7
        } else {
            9
        }
    })[0]
}

fn tile(seed: u64, rows: usize, heights: &[usize], x: usize, y: usize) -> u8 {
    if y < heights[x] {
        tree(seed, heights, x, y)
    } else {
        ground(seed, rows, x, y, y - heights[x])
    }
}

fn steps(zoom: usize) -> i64 {
    [4096, 2048, 1024, 512, 256, 128, 64, 32][zoom]
}

fn drive(
    (x, y, zoom): (i64, i64, usize),
    key: u8,
    (pointer_x, pointer_y): (usize, usize),
    (width, height): (usize, usize),
    (columns, rows): (usize, usize),
) -> (i64, i64, usize) {
    [(
        match key {
            b'+' => (zoom + 1).min(7),
            b'-' => zoom.saturating_sub(1),
            _ => zoom,
        },
        12 * steps(zoom),
    )]
    .map(|(next, shift)| {
        (
            (x + (pointer_x as i64 - width as i64 / 2) * (steps(zoom) - steps(next))
                + match key {
                    b'd' => shift,
                    b'a' => -shift,
                    _ => 0,
                })
            .clamp(0, columns as i64 * 1024),
            (y + (pointer_y as i64 - height as i64 / 2) * (steps(zoom) - steps(next))
                + match key {
                    b's' => shift,
                    b'w' => -shift,
                    _ => 0,
                })
            .clamp(0, rows as i64 * 1024),
            next,
        )
    })[0]
}

fn darken(color: u32) -> u32 {
    (0..3).fold(0xFF00_0000, |mixed, channel| mixed | ((color >> (8 * channel) & 255) * 100 / 256) << (8 * channel))
}

fn texel(id: u8, x: usize, y: usize) -> u32 {
    match id {
        1 => darken(texel(5, x, y)),
        2 => darken(texel(9, x, y)),
        3 => 0xFF14_0A0A,
        _ => tiles::PALETTES[id as usize - 4][(tiles::TEXELS[id as usize - 4][y * 16 + x] - 65) as usize],
    }
}

fn average(id: u8) -> u32 {
    match id {
        0 => 0,
        10 => 0xFF2C_2C34,
        11 => 0xFF3C_82D0,
        _ => (0..3).fold(0xFF00_0000, |mixed, channel| {
            mixed | ((0..256).map(|index| texel(id, index % 16, index / 16) >> (8 * channel) & 255).sum::<u32>() / 256) << (8 * channel)
        }),
    }
}

fn bar(pixels: &[core::sync::atomic::AtomicU32], width: usize, height: usize, part: usize) {
    (height * 3 / 4..(height * 3 / 4 + 8).min(height)).for_each(|y| {
        (0..320.min(width)).for_each(|dx| {
            pixels[y * width + (width - 320.min(width)) / 2 + dx].store(
                [0xFF3A_2A20, 0xFFF0_F0F0][(dx < part * 20) as usize],
                core::sync::atomic::Ordering::Relaxed,
            )
        })
    });
}

fn sky(pixels: &[core::sync::atomic::AtomicU32], width: usize, height: usize) {
    pixels.iter().enumerate().for_each(|(index, pixel)| {
        pixel.store(
            (0..3).fold(0xFF00_0000, |mixed, channel| {
                mixed
                    | (lerp([59, 143, 224][channel], [196, 230, 255][channel], index / width * 256 / height) as u32)
                        << (8 * channel)
            }),
            core::sync::atomic::Ordering::Relaxed,
        )
    });
}

fn cover(pixels: &[core::sync::atomic::AtomicU32], width: usize, height: usize, image: (usize, usize, &[u32])) {
    for (from_width, from_height) in [if width * image.1 >= height * image.0 {
        (image.0, height * image.0 / width)
    } else {
        (width * image.1 / height, image.1)
    }] {
        draw(
            pixels,
            width,
            (image.0, image.2),
            (0, 0, width, height),
            ((image.0 - from_width) / 2, (image.1 - from_height) / 2, from_width, from_height),
        )
    }
}

fn view(
    pixels: &[core::sync::atomic::AtomicU32],
    (width, height): (usize, usize),
    (columns, rows): (usize, usize),
    world: &[u8],
    colors: &[u32; 14],
    (x, y, zoom): (i64, i64, usize),
) {
    for step in [steps(zoom)] {
        (0..height).for_each(|row| {
            for v in [y + (row as i64 - height as i64 / 2) * step] {
                (0..width).for_each(|column| {
                    for u in [x + (column as i64 - width as i64 / 2) * step] {
                        Some((u >> 10, v >> 10))
                            .filter(|&(_, tile_y)| tile_y >= 0)
                            .and_then(|(tile_x, tile_y)| {
                                if tile_x < 0 || tile_x >= columns as i64 || tile_y >= rows as i64 {
                                    Some(0xFF0C_0C0E)
                                } else {
                                    Some(world[tile_y as usize * columns + tile_x as usize])
                                        .filter(|&id| id > 0)
                                        .map(|id| {
                                            if zoom >= 5 {
                                                texel(id, (u >> 6 & 15) as usize, (v >> 6 & 15) as usize)
                                            } else {
                                                colors[id as usize]
                                            }
                                        })
                                }
                            })
                            .into_iter()
                            .for_each(|color| {
                                pixels[row * width + column].store(color, core::sync::atomic::Ordering::Relaxed)
                            })
                    }
                })
            }
        })
    }
}

pub fn gui(
    pixels: &[core::sync::atomic::AtomicU32],
    width: usize,
    present: impl Fn(),
    halt: impl Fn() -> bool,
    input: impl Fn() -> Option<u8>,
    pointer: impl Fn() -> (usize, usize),
    background: (usize, usize, &[u32]),
    sprites: &[(usize, usize, &[u32])],
    world: Option<u64>,
) {
    checker(pixels, width);
    for (height, shown) in [(pixels.len() / width, sprites.iter().filter(|image| usable(image)).count())] {
        world.map_or_else(
            || {
                Some(background).filter(usable).into_iter().for_each(|image| cover(pixels, width, height, image));
                for columns in [(1..=shown).find(|columns| columns * columns >= shown).unwrap_or(1)] {
                    sprites
                        .iter()
                        .filter(|image| usable(image))
                        .enumerate()
                        .for_each(|(index, &(image_width, image_height, data))| {
                            for (cell_width, cell_height) in [(width / columns, height / shown.div_ceil(columns))] {
                                for (box_width, box_height) in [(cell_width * 9 / 10, cell_height * 9 / 10)] {
                                    for (draw_width, draw_height) in [(box_width / image_width).min(box_height / image_height)]
                                        .map(|factor| {
                                            if factor > 0 {
                                                (image_width * factor, image_height * factor)
                                            } else if image_width * box_height >= image_height * box_width {
                                                (box_width, image_height * box_width / image_width)
                                            } else {
                                                (image_width * box_height / image_height, box_height)
                                            }
                                        })
                                    {
                                        for (draw_width, draw_height) in [(draw_width.max(1), draw_height.max(1))] {
                                            draw(
                                                pixels,
                                                width,
                                                (image_width, data),
                                                (
                                                    index % columns * cell_width + cell_width.saturating_sub(draw_width) / 2,
                                                    index / columns * cell_height + cell_height.saturating_sub(draw_height) / 2,
                                                    draw_width,
                                                    draw_height,
                                                ),
                                                (0, 0, image_width, image_height),
                                            )
                                        }
                                    }
                                }
                            }
                        })
                }
                present();
                while halt() {}
            },
            |seed| {
                sky(pixels, width, height);
                present();
                for (columns, rows) in [(3840, 2160)] {
                    for (heights, colors) in [(
                        (0..columns).map(|x| surface(seed, x)).collect::<Vec<_>>(),
                        core::array::from_fn::<u32, 14, _>(|id| average(id as u8)),
                    )] {
                        for grid in [(0..16)
                            .flat_map(|part| {
                                bar(pixels, width, height, part);
                                present();
                                (part * columns * rows / 16..(part + 1) * columns * rows / 16)
                                    .map(|index| tile(seed, rows, &heights, index % columns, index / columns))
                            })
                            .collect::<Vec<u8>>()]
                        {
                            core::iter::successors(
                                Some((
                                    columns as i64 * 512,
                                    rows as i64 * 512,
                                    (0..8)
                                        .rev()
                                        .find(|&zoom| {
                                            columns as i64 * 1024 / steps(zoom) <= width as i64
                                                && rows as i64 * 1024 / steps(zoom) <= height as i64
                                        })
                                        .unwrap_or(0),
                                )),
                                |&camera| {
                                    Some(halt()).filter(|&on| on).map(|_| {
                                        core::iter::from_fn(|| input()).fold(camera, |camera, key| {
                                            drive(camera, key, pointer(), (width, height), (columns, rows))
                                        })
                                    })
                                },
                            )
                            .for_each(|camera| {
                                Some(background)
                                    .filter(usable)
                                    .map_or_else(|| sky(pixels, width, height), |image| cover(pixels, width, height, image));
                                view(pixels, (width, height), (columns, rows), &grid, &colors, camera);
                                (0..64).for_each(|bit| {
                                    (0..8).for_each(|dy| {
                                        (0..8).for_each(|dx| {
                                            pixels[dy * width + bit * 10 + dx].store(
                                                [0xFF00_0000, 0xFFFF_FFFF][(seed >> bit & 1) as usize],
                                                core::sync::atomic::Ordering::Relaxed,
                                            )
                                        })
                                    })
                                });
                                (0..columns).for_each(|tx| {
                                    for (px, py) in [(
                                        (tx as i64 * 1024 - camera.0) / steps(camera.2) + width as i64 / 2,
                                        (heights[tx] as i64 * 1024 - camera.1) / steps(camera.2) + height as i64 / 2,
                                    )] {
                                        Some((px, py))
                                            .filter(|&(px, py)| px >= 0 && px < width as i64 && py >= 0 && py < height as i64)
                                            .into_iter()
                                            .for_each(|(px, py)| {
                                                pixels[py as usize * width + px as usize]
                                                    .store(0xFF00_00FF, core::sync::atomic::Ordering::Relaxed)
                                            })
                                    }
                                });
                                present();
                            })
                        }
                    }
                }
            },
        )
    }
}

pub fn cli(
    pixels: &[core::sync::atomic::AtomicU32],
    width: usize,
    present: impl Fn(),
    halt: impl Fn() -> bool,
    key: impl Fn() -> Option<u8>,
    line: &[u8],
    prompt: &[u8],
) {
    pixels
        .iter()
        .for_each(|pixel| pixel.store(0xFF0A_0A0A, core::sync::atomic::Ordering::Relaxed));
    for (unit, state, floor) in [(
        (width / 1280).max(1) * 3,
        core::cell::Cell::new((0_usize, 0_usize, false)),
        core::cell::Cell::new(0_usize),
    )] {
        for fill in [|x: usize, y: usize, w: usize, h: usize, color: u32| {
            (y..y + h).for_each(|row| {
                (x..x + w).for_each(|column| {
                    pixels
                        .get(row * width + column)
                        .iter()
                        .for_each(|pixel| pixel.store(color, core::sync::atomic::Ordering::Relaxed))
                })
            })
        }] {
            for (cols, rows) in [(
                (width.saturating_sub(16 * unit) / (6 * unit)).max(1),
                ((pixels.len() / width).saturating_sub(16 * unit) / (10 * unit)).max(2),
            )] {
                for glyph in [|byte: u8, column: usize, row: usize, color: u32| {
                    (0..5).for_each(|gx| {
                        (0..7).for_each(|gy| {
                            fill(
                                8 * unit + column * 6 * unit + gx * unit,
                                8 * unit + row * 10 * unit + (gy + 1) * unit,
                                unit,
                                unit,
                                if b"\x00\x00\x00\x00\x00\x00\x00\x5F\x00\x00\x00\x07\x00\x07\x00\x14\x7F\x14\x7F\x14\x24\x2A\x7F\x2A\x12\x23\x13\x08\x64\x62\x36\x49\x55\x22\x50\x00\x05\x03\x00\x00\x00\x1C\x22\x41\x00\x00\x41\x22\x1C\x00\x14\x08\x3E\x08\x14\x08\x08\x3E\x08\x08\x00\x50\x30\x00\x00\x08\x08\x08\x08\x08\x00\x60\x60\x00\x00\x20\x10\x08\x04\x02\x3E\x51\x49\x45\x3E\x00\x42\x7F\x40\x00\x42\x61\x51\x49\x46\x21\x41\x45\x4B\x31\x18\x14\x12\x7F\x10\x27\x45\x45\x45\x39\x3C\x4A\x49\x49\x30\x01\x71\x09\x05\x03\x36\x49\x49\x49\x36\x06\x49\x49\x29\x1E\x00\x36\x36\x00\x00\x00\x56\x36\x00\x00\x08\x14\x22\x41\x00\x14\x14\x14\x14\x14\x00\x41\x22\x14\x08\x02\x01\x51\x09\x06\x32\x49\x79\x41\x3E\x7E\x11\x11\x11\x7E\x7F\x49\x49\x49\x36\x3E\x41\x41\x41\x22\x7F\x41\x41\x22\x1C\x7F\x49\x49\x49\x41\x7F\x09\x09\x09\x01\x3E\x41\x49\x49\x7A\x7F\x08\x08\x08\x7F\x00\x41\x7F\x41\x00\x20\x40\x41\x3F\x01\x7F\x08\x14\x22\x41\x7F\x40\x40\x40\x40\x7F\x02\x0C\x02\x7F\x7F\x04\x08\x10\x7F\x3E\x41\x41\x41\x3E\x7F\x09\x09\x09\x06\x3E\x41\x51\x21\x5E\x7F\x09\x19\x29\x46\x46\x49\x49\x49\x31\x01\x01\x7F\x01\x01\x3F\x40\x40\x40\x3F\x1F\x20\x40\x20\x1F\x3F\x40\x38\x40\x3F\x63\x14\x08\x14\x63\x07\x08\x70\x08\x07\x61\x51\x49\x45\x43\x00\x7F\x41\x41\x00\x02\x04\x08\x10\x20\x00\x41\x41\x7F\x00\x04\x02\x01\x02\x04\x40\x40\x40\x40\x40\x00\x01\x02\x04\x00\x20\x54\x54\x54\x78\x7F\x48\x44\x44\x38\x38\x44\x44\x44\x20\x38\x44\x44\x48\x7F\x38\x54\x54\x54\x18\x08\x7E\x09\x01\x02\x0C\x52\x52\x52\x3E\x7F\x08\x04\x04\x78\x00\x44\x7D\x40\x00\x20\x40\x44\x3D\x00\x7F\x10\x28\x44\x00\x00\x41\x7F\x40\x00\x7C\x04\x18\x04\x78\x7C\x08\x04\x04\x78\x38\x44\x44\x44\x38\x7C\x14\x14\x14\x08\x08\x14\x14\x18\x7C\x7C\x08\x04\x04\x08\x48\x54\x54\x54\x20\x04\x3F\x44\x40\x20\x3C\x40\x40\x20\x7C\x1C\x20\x40\x20\x1C\x3C\x40\x30\x40\x3C\x44\x28\x10\x28\x44\x0C\x50\x50\x50\x3C\x44\x64\x54\x4C\x44\x00\x08\x36\x41\x00\x00\x00\x7F\x00\x00\x00\x41\x36\x08\x00\x08\x04\x08\x10\x08".get(usize::from(byte.saturating_sub(32)) * 5 + gx).is_some_and(|bits| *bits >> gy & 1 == 1) {
                                    color
                                } else {
                                    0xFF0A_0A0A
                                },
                            )
                        })
                    })
                }] {
                    for advance in [|row: usize| {
                        if row + 1 == rows {
                            (8 * unit * width..(8 * unit + (rows - 1) * 10 * unit) * width)
                                .for_each(|index| {
                                    pixels
                                        .get(index)
                                        .zip(pixels.get(index + 10 * unit * width))
                                        .iter()
                                        .for_each(|(dst, src)| {
                                            dst.store(
                                                src.load(core::sync::atomic::Ordering::Relaxed),
                                                core::sync::atomic::Ordering::Relaxed,
                                            )
                                        })
                                });
                            fill(
                                8 * unit,
                                8 * unit + (rows - 1) * 10 * unit,
                                cols * 6 * unit,
                                10 * unit,
                                0xFF0A_0A0A,
                            );
                            row
                        } else {
                            row + 1
                        }
                    }] {
                        for step in [|byte: u8| {
                            for (column, row, _) in [state.get()] {
                                match byte {
                                    8 => {
                                        if column > floor.get() {
                                            fill(
                                                8 * unit + (column - 1) * 6 * unit,
                                                8 * unit + row * 10 * unit,
                                                6 * unit,
                                                10 * unit,
                                                0xFF0A_0A0A,
                                            );
                                            state.set((column - 1, row, true))
                                        }
                                    }
                                    10 => {
                                        floor.set(0);
                                        state.set((0, advance(row), true))
                                    }
                                    32..=126 => {
                                        glyph(byte, column, row, 0xFFE6_E6E6);
                                        if column + 1 == cols {
                                            floor.set(0);
                                            state.set((0, advance(row), true))
                                        } else {
                                            state.set((column + 1, row, true))
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }] {
                            for show in [|| {
                                prompt.iter().for_each(|byte| step(*byte));
                                floor.set(state.get().0)
                            }] {
                                Some(line)
                                    .filter(|text| !text.is_empty())
                                    .into_iter()
                                    .for_each(|text| {
                                        text.iter().for_each(|byte| step(*byte));
                                        step(10);
                                    });
                                show();
                                (0_u32..).try_for_each(|_| {
                                    for (column, row, visible) in [state.get()] {
                                        fill(
                                            8 * unit + column * 6 * unit,
                                            8 * unit + row * 10 * unit,
                                            5 * unit,
                                            9 * unit,
                                            0xFF0A_0A0A,
                                        );
                                        for typed in [core::iter::from_fn(|| key())
                                            .map(|byte| {
                                                step(byte);
                                                if byte == 10 {
                                                    show()
                                                }
                                            })
                                            .count()
                                            > 0]
                                        {
                                            for (column, row, _) in [state.get()] {
                                                fill(
                                                    8 * unit + column * 6 * unit,
                                                    8 * unit + row * 10 * unit,
                                                    5 * unit,
                                                    9 * unit,
                                                    if typed || !visible {
                                                        0xFFE6_E6E6
                                                    } else {
                                                        0xFF0A_0A0A
                                                    },
                                                );
                                                state.set((column, row, typed || !visible));
                                            }
                                        }
                                    }
                                    present();
                                    halt().then_some(())
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}
