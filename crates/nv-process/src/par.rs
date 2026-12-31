//! Spreading per-pixel work over the processor's threads.
//!
//! Everything here gives the same bytes whatever the number of threads: work
//! is only split where the parts do not depend on each other.

use std::cell::Cell;

thread_local! {
    static WORKER: Cell<bool> = const { Cell::new(false) };
}

/// Run `f` as one of several workers: what it calls does not start threads of
/// its own, so tiles rendered side by side do not multiply them.
pub(crate) fn as_worker<R>(f: impl FnOnce() -> R) -> R {
    let before = WORKER.replace(true);
    let out = f();
    WORKER.set(before);
    out
}

/// How many threads to use here: one inside a worker.
pub(crate) fn threads() -> usize {
    if WORKER.get() { 1 } else { std::thread::available_parallelism().map_or(1, |n| n.get()) }
}

/// Below this many values starting threads costs more than it saves.
const MIN_VALUES: usize = 60_000;

/// How long each part of `len` values is: whole pixels of three.
fn part_len(len: usize) -> usize {
    if len < MIN_VALUES { len.max(1) } else { (len / 3).div_ceil(threads()).max(1) * 3 }
}

/// Call `f` on matching parts of `out` and `input`, which are equally long and
/// hold three values per pixel.
pub(crate) fn zip_pixels<I: Sync, O: Send>(out: &mut [O], input: &[I], f: impl Fn(&mut [O], &[I]) + Sync) {
    debug_assert_eq!(out.len(), input.len());
    let part = part_len(out.len());
    if part >= out.len() {
        return f(out, input);
    }
    std::thread::scope(|s| {
        for (o, i) in out.chunks_mut(part).zip(input.chunks(part)) {
            let f = &f;
            s.spawn(move || as_worker(|| f(o, i)));
        }
    });
}

/// Call `f` on parts of `pixels`, three values per pixel, in place.
pub(crate) fn each_pixels<T: Send>(pixels: &mut [T], f: impl Fn(&mut [T]) + Sync) {
    let part = part_len(pixels.len());
    if part >= pixels.len() {
        return f(pixels);
    }
    std::thread::scope(|s| {
        for p in pixels.chunks_mut(part) {
            let f = &f;
            s.spawn(move || as_worker(|| f(p)));
        }
    });
}

/// `f` of each part of `input`, in order.
pub(crate) fn map_pixels<I: Sync, R: Send>(input: &[I], f: impl Fn(&[I]) -> R + Sync) -> Vec<R> {
    let part = part_len(input.len());
    if part >= input.len() {
        return vec![f(input)];
    }
    std::thread::scope(|s| {
        let f = &f;
        let jobs: Vec<_> = input.chunks(part).map(|i| s.spawn(move || as_worker(|| f(i)))).collect();
        jobs.into_iter().map(|j| j.join().expect("a worker does not panic")).collect()
    })
}

/// `f` of every item, in order, taken from a shared queue: for jobs of uneven size.
pub(crate) fn map_items<I: Sync, R: Send>(items: &[I], f: impl Fn(&I) -> R + Sync) -> Vec<R> {
    let n = threads().min(items.len());
    if n <= 1 {
        return items.iter().map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut done: Vec<(usize, R)> = std::thread::scope(|s| {
        let (f, next) = (&f, &next);
        let work = move || {
            as_worker(|| {
                let mut mine = Vec::new();
                while let Some((i, item)) = Some(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)).and_then(|i| Some((i, items.get(i)?))) {
                    mine.push((i, f(item)));
                }
                mine
            })
        };
        let jobs: Vec<_> = (0..n).map(|_| s.spawn(work)).collect();
        jobs.into_iter().flat_map(|j| j.join().expect("a worker does not panic")).collect()
    });
    done.sort_unstable_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, r)| r).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_cover_everything_once_and_in_order() {
        for n in [0usize, 3, 59_997, 60_000, 300_003] {
            let input: Vec<u32> = (0..n as u32).collect();
            let mut out = vec![0u32; n];
            zip_pixels(&mut out, &input, |o, i| {
                assert_eq!(o.len() % 3, 0);
                o.iter_mut().zip(i).for_each(|(o, i)| *o = i + 1);
            });
            assert!(out.iter().zip(&input).all(|(o, i)| *o == i + 1));
            each_pixels(&mut out, |p| p.iter_mut().for_each(|v| *v -= 1));
            assert_eq!(out, input);
            assert_eq!(map_pixels(&input, |p| p.to_vec()).concat(), input);
        }
        let items: Vec<usize> = (0..1000).collect();
        assert_eq!(map_items(&items, |i| i * 2), items.iter().map(|i| i * 2).collect::<Vec<_>>());
    }

    #[test]
    fn a_worker_starts_no_threads() {
        assert_eq!(as_worker(threads), 1);
        assert_eq!(as_worker(|| as_worker(threads)), 1);
        assert!(threads() >= 1);
    }
}
