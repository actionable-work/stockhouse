use crate::{PayloadObserver, chunked, small, transient};
use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
};
use stockhouse_upload_v2::{GroupCtx, SendPath, Transfer, TransferResult};
use stockhouse_wire_v3::{SMALL_NAR_MAX, SmallBatch, SmallPushError};

#[derive(Default)]
pub(crate) struct Dispatcher {
    pub(crate) observe: Option<PayloadObserver>,
}

enum Job {
    Small(Vec<usize>),
    Chunked(usize),
}

impl Job {
    fn is_chunked(&self) -> bool {
        matches!(self, Self::Chunked(_))
    }

    fn run(
        self,
        ctx: &GroupCtx<'_>,
        paths: &[SendPath<'_>],
        observe: Option<PayloadObserver>,
    ) -> Vec<(usize, TransferResult)> {
        match self {
            Self::Small(indices) => small::run(ctx, paths, indices, observe.as_ref()),
            Self::Chunked(index) => vec![(index, chunked::run(ctx, paths[index], observe))],
        }
    }
}

impl Transfer for Dispatcher {
    fn run(&self, ctx: &GroupCtx<'_>, paths: &[SendPath<'_>]) -> Vec<TransferResult> {
        if ctx.v3_refused() {
            return ctx.run_v2(paths);
        }
        let mut results = paths
            .iter()
            .map(|_| TransferResult::Stopped)
            .collect::<Vec<_>>();
        let mut jobs = split(paths, &mut results, ctx.zstd_level() != 0);
        schedule(ctx, paths, &mut jobs, &mut results, self.observe.as_ref());
        if !ctx.stopped() && ctx.v3_refused() {
            fallback(ctx, paths, jobs, &mut results);
        }
        results
    }
}

fn split(paths: &[SendPath<'_>], results: &mut [TransferResult], enabled: bool) -> VecDeque<Job> {
    let add = if enabled {
        SmallBatch::reserve_entry
    } else {
        SmallBatch::push
    };
    let mut batch = SmallBatch::new();
    let mut indices = Vec::new();
    let mut jobs = VecDeque::new();
    for (index, path) in paths.iter().copied().enumerate() {
        if path.info.nar_size > SMALL_NAR_MAX as u64 {
            jobs.push_back(Job::Chunked(index));
            continue;
        }
        match add(&mut batch, path.entry.id, path.info.nar_size as usize) {
            Ok(()) => {}
            Err(SmallPushError::BatchFull) => {
                jobs.push_back(Job::Small(std::mem::take(&mut indices)));
                batch = SmallBatch::new();
                add(&mut batch, path.entry.id, path.info.nar_size as usize)
                    .expect("fits in an empty batch");
            }
            Err(error) => {
                results[index] = transient(
                    path,
                    format_args!("invalid small NAR batch entry: {error:?}"),
                );
                continue;
            }
        }
        indices.push(index);
    }
    if !indices.is_empty() {
        jobs.push_back(Job::Small(indices));
    }
    jobs
}

fn schedule(
    ctx: &GroupCtx<'_>,
    paths: &[SendPath<'_>],
    jobs: &mut VecDeque<Job>,
    results: &mut [TransferResult],
    observe: Option<&PayloadObserver>,
) {
    std::thread::scope(|scope| {
        let (send, recv) = std::sync::mpsc::channel();
        let (mut active, mut chunked) = (0, 0);
        loop {
            while active < ctx.effective_inflight() && can_dispatch(ctx, jobs.front(), chunked) {
                let job = jobs.pop_front().expect("dispatchable job");
                let sender = send.clone();
                let large = job.is_chunked();
                let observe = observe.cloned();
                chunked += usize::from(large);
                active += 1;
                scope.spawn(move || {
                    let results = catch_unwind(AssertUnwindSafe(|| job.run(ctx, paths, observe)));
                    let _ = sender.send((large, results));
                });
            }
            if active == 0 {
                break;
            }
            let (large, result) = recv.recv().expect("worker reports its result");
            for (index, result) in result.unwrap_or_else(|panic| resume_unwind(panic)) {
                results[index] = result;
            }
            chunked -= usize::from(large);
            active -= 1;
        }
    });
}

fn can_dispatch(ctx: &GroupCtx<'_>, job: Option<&Job>, chunked: usize) -> bool {
    job.is_some_and(|job| {
        !ctx.stopped()
            && !ctx.v3_refused()
            && (!job.is_chunked() || chunked == 0 || !ctx.chunked_narrowed())
    })
}

fn fallback(
    ctx: &GroupCtx<'_>,
    paths: &[SendPath<'_>],
    jobs: VecDeque<Job>,
    output: &mut [TransferResult],
) {
    let mut indices = Vec::new();
    for job in jobs {
        match job {
            Job::Chunked(index) => indices.push(index),
            Job::Small(batch) => indices.extend(batch),
        }
    }
    indices.sort_unstable();
    let rest: Vec<_> = indices.iter().map(|&index| paths[index]).collect();
    for (index, result) in indices.into_iter().zip(ctx.run_v2(&rest)) {
        output[index] = result;
    }
}
