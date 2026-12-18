//! Bounded, frame-local video lookups for `obj.load("movie", ...)`.
//! Decoding belongs to the host worker; plans retain only Lua-visible results.

use super::{Arc, LuaError, LuaUserdata, Path, Rc, ScriptPixels, Vm, host_error};
use std::cell::RefCell;

/// One host-decoded frame and the duration exposed by the classic loader.
#[derive(Debug)]
pub struct ScriptMovie {
    pub pixels: Arc<ScriptPixels>,
    pub duration: f64,
}

impl ScriptMovie {
    /// Bound both a single rgba frame and all distinct frames on one layer.
    pub const MAX_BYTES: usize = 64 * 1024 * 1024;
}

#[derive(Debug)]
struct Entry {
    path: String,
    time: u64,
    alpha: bool,
    movie: Option<Arc<ScriptMovie>>,
}

#[derive(Debug, Default)]
struct Cache {
    entries: Vec<Entry>,
    bytes: usize,
}

#[derive(Debug, Clone)]
pub(super) struct Files {
    decode: fn(&Path, f64, bool) -> Option<ScriptMovie>,
    cache: Rc<RefCell<Cache>>,
}

impl LuaUserdata for Files {}

impl Files {
    pub(super) fn new(decode: fn(&Path, f64, bool) -> Option<ScriptMovie>) -> Self {
        Self {
            decode,
            cache: Rc::default(),
        }
    }

    /// Reuse both successful and failed loads across object/screen retries.
    /// `time` is normalized only for the cache key; the source rate selects
    /// the actual frame in the host decoder.
    pub(super) fn read(
        &self,
        vm: &mut Vm,
        path: String,
        time: f64,
        alpha: bool,
    ) -> Result<Option<Arc<ScriptMovie>>, LuaError> {
        let time = if time == 0.0 { 0.0 } else { time };
        let mut cache = self.cache.borrow_mut();
        if let Some(entry) = cache.entries.iter().find(|entry| {
            entry.path == path && entry.time == time.to_bits() && entry.alpha == alpha
        }) {
            return Ok(entry.movie.clone());
        }
        if cache.entries.len() >= 8 {
            return Err(host_error(vm, "movie load budget exceeded"));
        }
        let movie = (self.decode)(Path::new(&path), time, alpha)
            .filter(|movie| {
                movie.pixels.valid() && movie.duration.is_finite() && movie.duration >= 0.0
            })
            .map(Arc::new);
        if let Some(movie) = &movie {
            let total = cache
                .bytes
                .checked_add(movie.pixels.rgba.len())
                .filter(|total| *total <= ScriptMovie::MAX_BYTES)
                .ok_or_else(|| host_error(vm, "movie memory budget exceeded"))?;
            cache.bytes = total;
        }
        cache.entries.push(Entry {
            path,
            time: time.to_bits(),
            alpha,
            movie: movie.clone(),
        });
        Ok(movie)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movie_limit_bounds_valid_frames_and_reported_duration() {
        for (pixels, duration) in [
            (
                ScriptPixels {
                    width: 0,
                    height: 0,
                    rgba: Vec::new(),
                },
                1.0,
            ),
            (
                ScriptPixels {
                    width: 2,
                    height: 1,
                    rgba: vec![0; 7],
                },
                1.0,
            ),
            (
                ScriptPixels {
                    width: 1,
                    height: 1,
                    rgba: vec![0; 4],
                },
                f64::NAN,
            ),
            (
                ScriptPixels {
                    width: 1,
                    height: 1,
                    rgba: vec![0; 4],
                },
                -1.0,
            ),
        ] {
            let movie = ScriptMovie {
                pixels: Arc::new(pixels),
                duration,
            };
            assert!(!(movie.pixels.valid() && movie.duration.is_finite() && movie.duration >= 0.0));
        }
    }
}
