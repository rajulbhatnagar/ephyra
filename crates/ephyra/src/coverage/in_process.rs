// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! The in-process coverage source: the [`Model`] of the running binary and
//! the [`Delta`] of each input, read from its own LLVM counters. The reader
//! is the `coverage` feature's; without it (`coverage-model` alone) this
//! source is never available and the runner collects no coverage.

use std::{
    ops::Range,
    sync::{
        Arc,
        Condvar,
        Mutex,
    },
};

use super::model::{
    Delta,
    Model,
};

/// Whether this binary's own counters can be read: the `coverage` feature
/// is on and the build is instrumented.
pub(crate) fn available() -> bool {
    #[cfg(feature = "coverage")]
    {
        super::counters::available()
    }
    #[cfg(not(feature = "coverage"))]
    {
        false
    }
}

/// The `coverage_unavailable` warning, for a run that asked for coverage
/// when [`available`] is false.
#[cfg(feature = "coverage")]
pub(crate) const UNAVAILABLE: &str = "coverage was requested but this binary is not instrumented; build with RUSTFLAGS=\"-C instrument-coverage\" (for C or C++ linked into the test binary, see docs/recipes/cpp.md in the ephyra repository)";
#[cfg(not(feature = "coverage"))]
pub(crate) const UNAVAILABLE: &str = "coverage was requested but ephyra was built without its `coverage` feature, which reads this binary's own counters; enable it and build with RUSTFLAGS=\"-C instrument-coverage\" (for C or C++ linked into the test binary, see docs/recipes/cpp.md in the ephyra repository)";

static HELD: Mutex<bool> = Mutex::new(false);
static FREED: Condvar = Condvar::new();

/// Holds the process-wide coverage lock; dropping it releases the lock.
/// Unlike a `MutexGuard` it may move between threads, so a [`Run`](crate::Run)
/// can own one.
#[derive(Debug)]
pub(crate) struct Lease(());

impl Drop for Lease {
    fn drop(&mut self) {
        let mut held = HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *held = false;
        FREED.notify_one();
    }
}

/// The process-wide lock coverage-using phases hold so that ephyra's own
/// runs do not pollute each other's deltas. Other test threads are not
/// stopped by it; run with `RUST_TEST_THREADS=1` for exact attribution.
pub(crate) fn lock() -> Lease {
    let mut held = HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    while *held {
        held = FREED.wait(held).unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    *held = true;
    Lease(())
}

/// The model of the running binary, built once per process from its
/// profile data and coverage mapping; `None` without the `coverage`
/// feature. Meaningful only when [`available`].
pub(crate) fn model() -> Option<Arc<Model>> {
    #[cfg(feature = "coverage")]
    {
        static MODEL: std::sync::OnceLock<Arc<Model>> = std::sync::OnceLock::new();
        let model = MODEL.get_or_init(|| {
            let functions = super::counters::Functions::get();
            let Ok(mapping) = super::mapping::read_current_exe() else {
                return Arc::new(Model::new(functions.all().to_vec(), None));
            };
            let absent = functions.absent(&mapping);
            let keys = functions.keys().iter().copied().chain(absent.iter().map(|a| a.key));
            let keys: Vec<_> = keys.collect();
            let map = mapping.into_source_map(keys);
            let absent = absent.into_iter().map(|a| (a.function, a.krate)).collect();
            Arc::new(Model::with_absent(functions.all().to_vec(), absent, Some(map)))
        });
        Some(Arc::clone(model))
    }
    #[cfg(not(feature = "coverage"))]
    {
        None
    }
}

/// The counters of a window before an input ran.
#[cfg(feature = "coverage")]
pub(crate) type Before = super::counters::Snapshot;
/// The counters of a window before an input ran; there are none to read
/// without the `coverage` feature.
#[cfg(not(feature = "coverage"))]
pub(crate) enum Before {}

/// Read the counters in `window` before running an input; `None` when
/// they cannot be read.
pub(crate) fn begin(window: &Range<usize>) -> Option<Before> {
    #[cfg(feature = "coverage")]
    {
        super::counters::snapshot_range(window)
    }
    #[cfg(not(feature = "coverage"))]
    {
        let _ = window;
        None
    }
}

/// The counters in `window` that the input incremented since `before`.
pub(crate) fn end(before: Before, window: &Range<usize>) -> Delta {
    #[cfg(feature = "coverage")]
    {
        let after = super::counters::snapshot_range(window).unwrap_or_else(|| before.clone());
        before.delta(&after)
    }
    #[cfg(not(feature = "coverage"))]
    {
        let _ = window;
        match before {}
    }
}

/// Write a profraw image of the process's counters to `<dir>/<name>.profraw`
/// for `llvm-cov`. The image covers everything that ran in the process so
/// far, not only this property.
#[cfg(feature = "coverage")]
pub(crate) fn write_profraw(
    dir: &std::path::Path,
    name: &str,
) -> std::io::Result<std::path::PathBuf> {
    let image = super::counters::profraw_image()
        .ok_or_else(|| std::io::Error::other("coverage unavailable"))?;
    crate::write_named(dir, name, "profraw", &image)
}
