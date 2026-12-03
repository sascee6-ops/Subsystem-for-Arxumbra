#![no_std]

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

fn top(seed: u64, column: usize) -> usize {
    3 + (hash(seed, column / 4, 0) as usize % 4 * (4 - column % 4)
        + hash(seed, column / 4 + 1, 0) as usize % 4 * (column % 4)
        + 2)
        / 4
}

pub fn gui(
    pixels: &[core::sync::atomic::AtomicU32],
    width: usize,
    present: impl Fn(),
    halt: impl Fn() -> bool,
    background: (usize, usize, &[u32]),
    sprites: &[(usize, usize, &[u32])],
    world: Option<u64>,
) {
    checker(pixels, width);
    for (height, shown) in [(
        pixels.len() / width,
        sprites.iter().filter(|image| usable(image) && world.is_none()).count(),
    )] {
        Some(background)
            .filter(usable)
            .into_iter()
            .for_each(|(image_width, image_height, data)| {
                for (from_width, from_height) in [if width * image_height >= height * image_width {
                    (image_width, height * image_width / width)
                } else {
                    (width * image_height / height, image_height)
                }] {
                    draw(
                        pixels,
                        width,
                        (image_width, data),
                        (0, 0, width, height),
                        (
                            (image_width - from_width) / 2,
                            (image_height - from_height) / 2,
                            from_width,
                            from_height,
                        ),
                    )
                }
            });
        for columns in [(1..=shown).find(|columns| columns * columns >= shown).unwrap_or(1)] {
            sprites
                .iter()
                .filter(|image| usable(image) && world.is_none())
                .enumerate()
                .for_each(|(index, &(image_width, image_height, data))| {
                    for (cell_width, cell_height) in [(width / columns, height / shown.div_ceil(columns))] {
                        for (box_width, box_height) in [(cell_width * 9 / 10, cell_height * 9 / 10)] {
                            for (draw_width, draw_height) in [(box_width / image_width)
                                .min(box_height / image_height)]
                            .map(|factor| {
                                if factor > 0 {
                                    (image_width * factor, image_height * factor)
                                } else if image_width * box_height >= image_height * box_width {
                                    (box_width, image_height * box_width / image_width)
                                } else {
                                    (image_width * box_height / image_height, box_height)
                                }
                            }) {
                                for (draw_width, draw_height) in [(draw_width.max(1), draw_height.max(1))] {
                                    draw(
                                        pixels,
                                        width,
                                        (image_width, data),
                                        (
                                            index % columns * cell_width
                                                + cell_width.saturating_sub(draw_width) / 2,
                                            index / columns * cell_height
                                                + cell_height.saturating_sub(draw_height) / 2,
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
        world.into_iter().for_each(|seed| {
            sprites
                .iter()
                .find(|image| usable(image))
                .into_iter()
                .for_each(|&(reference_width, reference_height, _)| {
                    for (cell_width, cell_height) in [(width / 25 / reference_width).min(height / 12 / reference_height)]
                        .map(|factor| {
                            if factor > 0 {
                                (reference_width * factor, reference_height * factor)
                            } else {
                                ((width / 25).max(1), (height / 12).max(1))
                            }
                        })
                    {
                        (0..25 * 12_usize).for_each(|cell| {
                            for (column, row) in [(cell % 25, cell / 25)] {
                                row.checked_sub(top(seed, column))
                                    .and_then(|depth| {
                                        (match depth {
                                            0 => &[1, 0][..],
                                            1..=2 => &[0, 1][..],
                                            _ if hash(seed, column, row) % 9 == 0 => &[3, 2, 0, 1][..],
                                            _ => &[2, 0, 1][..],
                                        })
                                        .iter()
                                        .find_map(|&index| sprites.get(index).filter(|image| usable(image)))
                                    })
                                    .into_iter()
                                    .for_each(|&(image_width, image_height, data)| {
                                        draw(
                                            pixels,
                                            width,
                                            (image_width, data),
                                            (
                                                width.saturating_sub(25 * cell_width) / 2 + column * cell_width,
                                                height.saturating_sub(12 * cell_height) / 2 + row * cell_height,
                                                cell_width,
                                                cell_height,
                                            ),
                                            (0, 0, image_width, image_height),
                                        )
                                    })
                            }
                        })
                    }
                })
        })
    }
    present();
    while halt() {}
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
