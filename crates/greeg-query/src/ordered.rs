//! Work over a list on several threads, handing the results over in list
//! order with a bounded number held: what a streamed answer needs.

use anyhow::Result;
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};

type Outcome<R> = std::thread::Result<Vec<R>>;

/// Items a worker claims at once: one lock and one wake per chunk, not per item.
pub(crate) const CHUNK: usize = 32;

struct State<R> {
    /// Chunks claimed, and the first not yet emitted.
    claimed: usize,
    emitted: usize,
    done: BTreeMap<usize, Outcome<R>>,
    /// Results the chunk being emitted hands over while it runs, at most one.
    live: Option<R>,
    /// The number of chunks, once the items ran out.
    total: Option<usize>,
    stop: bool,
}

/// Run `work` on each item `items` yields, with `threads` workers (each with
/// its own `init()` state), and pass the results to `emit` in item order, on
/// the calling thread. Workers take chunks of items as they come, so a slow
/// source (a walk) overlaps the work, and stay about `window` items (at least
/// a chunk per worker) ahead of the next one to emit. An error from `emit`
/// stops the workers and is returned; a panic in `work` is resumed here.
/// Either sets `stopped`, so a source that waits for its items can end.
#[cfg(test)]
pub(crate) fn run<T: Send, S, R: Send>(
    items: impl Iterator<Item = T> + Send,
    threads: usize,
    window: usize,
    stopped: &AtomicBool,
    init: impl Fn() -> S + Sync,
    work: impl Fn(&mut S, T) -> Option<R> + Sync,
    emit: &mut dyn FnMut(R) -> Result<()>,
) -> Result<()> {
    let parts = |s: &mut S, t: T, put: &mut dyn FnMut(R)| {
        if let Some(r) = work(s, t) {
            put(r);
        }
    };
    run_parts(items, threads, window, stopped, init, parts, emit)
}

/// [`run`] for work that hands over several results per item, through the
/// `put` it is given. Those of the next item to emit reach `emit` while the
/// work goes on, one at a time. A later item's work stops at its second
/// result until every earlier item is emitted, so a worker holds at most the
/// results of its first `put` and the one it waits to hand over.
pub(crate) fn run_parts<T: Send, S, R: Send>(
    items: impl Iterator<Item = T> + Send,
    threads: usize,
    window: usize,
    stopped: &AtomicBool,
    init: impl Fn() -> S + Sync,
    work: impl Fn(&mut S, T, &mut dyn FnMut(R)) + Sync,
    emit: &mut dyn FnMut(R) -> Result<()>,
) -> Result<()> {
    let threads = threads.max(1);
    // every worker can hold a chunk while the writer waits for another
    let ahead = window.div_ceil(CHUNK).max(threads + 1);
    // the source, and the id of the chunk it gives next
    let source = Mutex::new((items.fuse(), 0usize));
    let state = Mutex::new(State {
        claimed: 0,
        emitted: 0,
        done: BTreeMap::new(),
        live: None,
        total: None,
        stop: false,
    });
    // the writer waits for its next chunk; workers wait for room
    let (ready, room) = (Condvar::new(), Condvar::new());
    std::thread::scope(|sc| {
        for _ in 0..threads {
            sc.spawn(|| {
                let mut s = init();
                loop {
                    {
                        let mut st = state.lock().unwrap();
                        while !st.stop && st.total.is_none() && st.claimed >= st.emitted + ahead {
                            st = room.wait(st).unwrap();
                        }
                        if st.stop || st.total.is_some() {
                            return;
                        }
                        st.claimed += 1;
                    }
                    let (c, part) = {
                        let mut src = source.lock().unwrap();
                        let part: Vec<T> = src.0.by_ref().take(CHUNK).collect();
                        src.1 += usize::from(!part.is_empty());
                        (src.1.wrapping_sub(1), part)
                    };
                    let mut st = state.lock().unwrap();
                    if part.is_empty() {
                        let n = source.lock().unwrap().1;
                        st.total = Some(n);
                        ready.notify_one();
                        room.notify_all();
                        return;
                    }
                    drop(st);
                    let r = catch_unwind(AssertUnwindSafe(|| {
                        let mut acc: Vec<R> = Vec::new();
                        for t in part {
                            let mut puts = 0usize;
                            work(&mut s, t, &mut |r| {
                                puts += 1;
                                let mut st = state.lock().unwrap();
                                if puts > 1 {
                                    while !st.stop && st.emitted != c {
                                        st = room.wait(st).unwrap();
                                    }
                                }
                                if st.emitted != c || st.stop {
                                    acc.push(r);
                                    return;
                                }
                                // the chunk the caller is on: hand over what
                                // came before, then this, one at a time
                                for r in acc.drain(..).chain(std::iter::once(r)) {
                                    while !st.stop && st.live.is_some() {
                                        st = room.wait(st).unwrap();
                                    }
                                    if st.stop {
                                        return;
                                    }
                                    st.live = Some(r);
                                    ready.notify_one();
                                }
                            });
                        }
                        acc
                    }));
                    let failed = r.is_err();
                    st = state.lock().unwrap();
                    st.done.insert(c, r);
                    st.stop |= failed;
                    if c == st.emitted || failed {
                        ready.notify_one();
                    }
                }
            });
        }
        let mut result = Ok(());
        let mut c = 0;
        'chunks: loop {
            let r = {
                let mut st = state.lock().unwrap();
                loop {
                    if let Some(r) = st.live.take() {
                        room.notify_all();
                        drop(st);
                        if let Err(e) = emit(r) {
                            stopped.store(true, Relaxed);
                            state.lock().unwrap().stop = true;
                            room.notify_all();
                            return Err(e);
                        }
                        st = state.lock().unwrap();
                        continue;
                    }
                    if let Some(r) = st.done.remove(&c) {
                        break r;
                    }
                    if st.total.is_some_and(|n| c >= n) {
                        break 'chunks;
                    }
                    st = ready.wait(st).unwrap();
                }
            };
            match r {
                Ok(rs) => {
                    for r in rs {
                        if let Err(e) = emit(r) {
                            stopped.store(true, Relaxed);
                            result = Err(e);
                            break 'chunks;
                        }
                    }
                }
                Err(panic) => {
                    stopped.store(true, Relaxed);
                    state.lock().unwrap().stop = true;
                    room.notify_all();
                    resume_unwind(panic);
                }
            }
            c += 1;
            state.lock().unwrap().emitted = c;
            room.notify_all();
        }
        state.lock().unwrap().stop = true;
        room.notify_all();
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    #[test]
    fn results_arrive_in_order_with_a_bounded_lead() {
        let items: Vec<usize> = (0..500).collect();
        let (started, emitted) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let lead = AtomicUsize::new(0);
        let mut got = Vec::new();
        run(
            items.iter().copied(),
            8,
            16,
            &AtomicBool::new(false),
            || (),
            |_, i| {
                started.fetch_add(1, Relaxed);
                lead.fetch_max(i - emitted.load(Relaxed), Relaxed);
                (i % 3 != 0).then_some(i * 2)
            },
            &mut |r| {
                emitted.store(r / 2 + 1, Relaxed);
                got.push(r);
                Ok(())
            },
        )
        .unwrap();
        let want: Vec<usize> = items
            .iter()
            .filter(|i| *i % 3 != 0)
            .map(|i| i * 2)
            .collect();
        assert_eq!(got, want);
        assert_eq!(started.load(Relaxed), 500);
        // chunks of CHUNK items, at least one per worker beyond the one written
        let bound = (16usize.div_ceil(CHUNK).max(9) + 1) * CHUNK;
        assert!(lead.load(Relaxed) < bound, "{}", lead.load(Relaxed));
    }

    #[test]
    fn an_item_with_several_results_hands_them_over_in_order() {
        let items: Vec<usize> = (0..200).collect();
        let (emitted, lead) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let mut got = Vec::new();
        run_parts(
            items.iter().copied(),
            4,
            16,
            &AtomicBool::new(false),
            || (),
            |_, i, put| {
                lead.fetch_max(i.saturating_sub(emitted.load(Relaxed)), Relaxed);
                let parts = if i == 57 { 10 } else { 1 };
                for k in 0..parts {
                    put((i, k));
                }
            },
            &mut |(i, k)| {
                emitted.store(i, Relaxed);
                got.push((i, k));
                Ok(())
            },
        )
        .unwrap();
        let want: Vec<(usize, usize)> = items
            .iter()
            .flat_map(|&i| (0..if i == 57 { 10 } else { 1 }).map(move |k| (i, k)))
            .collect();
        assert_eq!(got, want);
        let bound = (16usize.div_ceil(CHUNK).max(5) + 1) * CHUNK;
        assert!(lead.load(Relaxed) < bound, "{}", lead.load(Relaxed));
    }

    #[test]
    fn an_emit_error_stops_the_workers() {
        let items: Vec<usize> = (0..10_000).collect();
        let started = AtomicUsize::new(0);
        let r = run(
            items.iter().copied(),
            4,
            8,
            &AtomicBool::new(false),
            || (),
            |_, i| {
                started.fetch_add(1, Relaxed);
                Some(i)
            },
            &mut |i| {
                if i == 20 {
                    anyhow::bail!("stop")
                }
                Ok(())
            },
        );
        assert!(r.is_err());
        assert!(
            started.load(Relaxed) <= 7 * CHUNK,
            "{}",
            started.load(Relaxed)
        );
    }

    #[test]
    fn a_panic_in_work_reaches_the_caller() {
        let items: Vec<usize> = (0..100).collect();
        let r = catch_unwind(AssertUnwindSafe(|| {
            run(
                items.iter().copied(),
                4,
                8,
                &AtomicBool::new(false),
                || (),
                |_, i| {
                    assert!(i != 37, "boom");
                    Some(i)
                },
                &mut |_| Ok(()),
            )
        }));
        assert!(r.is_err());
    }

    #[test]
    fn an_emit_error_ends_a_source_that_waits() {
        let stopped = AtomicBool::new(false);
        let t0 = Instant::now();
        // a chunk, then a source that waits, as a walk can, until the run stops
        let mut n = 0;
        let items = std::iter::from_fn(|| {
            n += 1;
            if n <= CHUNK {
                return Some(n);
            }
            while !stopped.load(Relaxed) && t0.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(1));
            }
            None
        });
        let r = run(items, 2, 8, &stopped, || (), |_, i| Some(i), &mut |_| {
            anyhow::bail!("stop")
        });
        assert!(r.is_err());
        assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    }
}
