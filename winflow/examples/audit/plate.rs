// Two colored bars painted at 1/4 and 3/4 of each synthetic client area are
// transformed by the same row-wise affine map as the window. Reconstruct the
// *moving* edges from those bars, independently of any rectangle underneath.
pub fn plate_pixels(row: &[u32], red: bool) -> usize {
    let channels = |p: u32| ((p >> 16) & 255, (p >> 8) & 255, p & 255);
    let marker = |p: u32| {
        let (r, g, b) = channels(p);
        if red {
            g > 170 && g > r + 90 && g > b + 90
        } else {
            r > 170 && g > 170 && b < 90
        }
    };
    let mut runs = [0_i32; 2];
    let mut count = 0;
    let mut start = 0;
    for i in 0..=row.len() {
        if i < row.len() && marker(row[i]) {
            continue;
        }
        if i - start >= 5 {
            if count == 2 {
                return 0;
            }
            runs[count] = (start + i - 1) as i32;
            count += 1;
        }
        start = i + 1;
    }
    if count != 2 || runs[1] - runs[0] < 160 {
        return 0;
    }
    let left = (3 * runs[0] - runs[1]) / 4;
    let right = (3 * runs[1] - runs[0]) / 4;
    let backing = |x: i32| {
        let Some(&px) = row.get(x as usize) else { return false };
        let (r, g, b) = channels(px);
        let white = r > 205 && g > 205 && b > 205;
        white || if red {
            r > 200 && g < 85 && b < 85
        } else {
            b > 200 && r < 85 && g < 115
        }
    };
    // Exclude the rasterization belt (marker rounding, bilinear filtering,
    // antialiasing and border). A real plate is contiguous next to the edge.
    let margin = 5;
    let outside_left = (margin..=96).take_while(|d| backing(left - d)).count();
    let outside_right = (margin..=96).take_while(|d| backing(right + d)).count();
    outside_left.max(outside_right)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw(row: &mut [u32], left: usize, width: usize, red: bool) {
        row[left..left + width].fill(if red { 0xff2020 } else { 0x0040ff });
        for q in [1, 3] {
            let x = left + width * q / 4;
            row[x - 12..x + 12].fill(if red { 0x20ff20 } else { 0xffff20 });
        }
    }

    #[test]
    fn moving_markers_expose_full_size_plate() {
        for red in [true, false] {
            for white in [true, false] {
                let mut row = [0x181818; 2560];
                draw(&mut row, 193, 614, red);
                if white {
                    row[193..807].fill(0xffffff);
                }
                draw(&mut row, 224, 603, red);
                assert!(plate_pixels(&row, red) >= 20);
            }
        }
    }

    #[test]
    fn clean_motion_is_not_a_plate() {
        for red in [true, false] {
            for width in [113, 521, 614, 615, 2400, 2560] {
                let mut row = [0x181818; 2560];
                draw(&mut row, (2560 - width) / 2, width, red);
                assert_eq!(plate_pixels(&row, red), 0);
            }
        }
    }
}
