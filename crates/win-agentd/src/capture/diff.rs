use win_agent_proto::RectI32;
use xxhash_rust::xxh3::Xxh3;

pub const TILE_SIZE: u32 = 64;

#[derive(Debug, Clone)]
pub struct TileGridHash {
    pub width: u32,
    pub height: u32,
    pub cols: u32,
    pub rows: u32,
    pub hashes: Vec<u64>,
}

/// Fast sampled signature hashing every 4th scanline via streaming Xxh3 for
/// low-bandwidth quiescence polling.
pub fn fast_quiescence_signature(bgra: &[u8], width: u32, height: u32) -> u64 {
    let stride = width as usize * 4;
    if width == 0 || height == 0 || bgra.len() < stride * height as usize {
        return 0;
    }
    let mut hasher = Xxh3::new();
    for y in (0..height as usize).step_by(4) {
        let off = y * stride;
        hasher.update(&bgra[off..off + stride]);
    }
    hasher.digest()
}

impl TileGridHash {
    pub fn compute_bgra(bgra: &[u8], width: u32, height: u32) -> Self {
        if width == 0 || height == 0 || bgra.len() < (width as usize * height as usize * 4) {
            return Self {
                width,
                height,
                cols: 0,
                rows: 0,
                hashes: Vec::new(),
            };
        }
        let cols = width.div_ceil(TILE_SIZE);
        let rows = height.div_ceil(TILE_SIZE);
        let stride = width as usize * 4;
        let mut hashes = Vec::with_capacity((cols * rows) as usize);
        let mut hasher = Xxh3::new();

        for ty in 0..rows {
            let y0 = ty * TILE_SIZE;
            let y1 = ((ty + 1) * TILE_SIZE).min(height);
            for tx in 0..cols {
                let x0 = tx * TILE_SIZE;
                let x1 = ((tx + 1) * TILE_SIZE).min(width);
                let row_bytes = ((x1 - x0) * 4) as usize;
                hasher.reset();
                for y in y0..y1 {
                    let off = y as usize * stride + (x0 as usize * 4);
                    hasher.update(&bgra[off..off + row_bytes]);
                }
                hashes.push(hasher.digest());
            }
        }

        Self {
            width,
            height,
            cols,
            rows,
            hashes,
        }
    }

    /// Returns `(changed_tile_count, Option<dirty_pixel_rect_in_image_coords>)`.
    /// Returns `(0, None)` if frames match identically.
    pub fn diff(&self, other: &Self, context_pad_px: i32) -> (usize, Option<RectI32>) {
        if self.width != other.width
            || self.height != other.height
            || self.cols != other.cols
            || self.rows != other.rows
            || self.hashes.len() != other.hashes.len()
        {
            return (
                other.hashes.len().max(1),
                Some(RectI32::new(0, 0, other.width as i32, other.height as i32)),
            );
        }

        let mut min_tx = u32::MAX;
        let mut min_ty = u32::MAX;
        let mut max_tx = 0u32;
        let mut max_ty = 0u32;
        let mut changed = 0usize;

        for ty in 0..self.rows {
            for tx in 0..self.cols {
                let idx = (ty * self.cols + tx) as usize;
                if self.hashes[idx] != other.hashes[idx] {
                    changed += 1;
                    min_tx = min_tx.min(tx);
                    min_ty = min_ty.min(ty);
                    max_tx = max_tx.max(tx);
                    max_ty = max_ty.max(ty);
                }
            }
        }

        if changed == 0 {
            return (0, None);
        }

        let pad = context_pad_px.max(0);
        let left = ((min_tx * TILE_SIZE) as i32 - pad).max(0);
        let top = ((min_ty * TILE_SIZE) as i32 - pad).max(0);
        let right = (((max_tx + 1) * TILE_SIZE) as i32 + pad).min(self.width as i32);
        let bottom = (((max_ty + 1) * TILE_SIZE) as i32 + pad).min(self.height as i32);
        (changed, Some(RectI32::new(left, top, right, bottom)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_diff_detects_unchanged_and_localized_dirty_box() {
        let w = 256u32;
        let h = 256u32;
        let mut img_a = vec![42u8; (w * h * 4) as usize];
        let hash_a = TileGridHash::compute_bgra(&img_a, w, h);
        let hash_a2 = TileGridHash::compute_bgra(&img_a, w, h);
        assert_eq!(hash_a.diff(&hash_a2, 8), (0, None));

        // Mutate one pixel in tile (tx=2, ty=1) -> x in [128..192), y in [64..128)
        let px_idx = ((80 * w + 140) * 4) as usize;
        img_a[px_idx] = 250;
        let hash_b = TileGridHash::compute_bgra(&img_a, w, h);
        let (changed, dirty) = hash_a.diff(&hash_b, 8);
        assert_eq!(changed, 1);
        assert_eq!(dirty, Some(RectI32::new(120, 56, 200, 136)));

        let sig_a = fast_quiescence_signature(&img_a, w, h);
        let sig_a2 = fast_quiescence_signature(&img_a, w, h);
        assert_eq!(sig_a, sig_a2);
        let mut img_b = img_a.clone();
        img_b[0] ^= 0xFF; // row 0 is sampled by step_by(4)
        assert_ne!(sig_a, fast_quiescence_signature(&img_b, w, h));
    }
}
