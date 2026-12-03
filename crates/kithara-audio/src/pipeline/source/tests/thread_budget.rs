use kithara_platform::{
    time::{Duration, timeout},
    tokio::{runtime::Builder, task::spawn_blocking_on},
};
use kithara_test_utils::kithara;

use super::{
    rebuild::{PreparationWake, test_source},
    transition::incoming_plan,
};
use crate::AudioSource;

#[kithara::test(native, flash(false), timeout(Duration::from_secs(10)))]
#[case::one(1)]
#[case::four(4)]
fn incoming_transitions_release_the_single_blocking_thread(#[case] count: usize) {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("single-slot runtime");
    runtime.block_on(async {
        let mut sources = Vec::new();
        for _ in 0..count {
            let mut fixture = test_source(1).await;
            let wake = PreparationWake::install(&mut fixture.source);
            fixture.control.set_exact_plan(incoming_plan());
            fixture.control.set_exact_reader_ready();
            fixture.source.prepare_deferred();
            let prepared = timeout(Duration::from_secs(1), wake.notified()).await;
            sources.push(fixture.source);
            if prepared.is_err() {
                drop(sources);
                panic!("incoming construction must complete on the single pool slot");
            }
            let source = sources.last_mut().expect("retained source");
            let (transition, prepared) = source
                .decode
                .poll_incoming_build()
                .expect("completion must be published before its wake");
            let prepared = prepared.expect("incoming generation must build");
            assert!(
                source
                    .decode
                    .install_incoming(transition, prepared.generation)
                    .is_none()
            );
            assert!(source.decode.incoming_is_priming(transition));
            let available = timeout(
                Duration::from_secs(1),
                spawn_blocking_on(runtime.handle(), || 7),
            )
            .await;
            if available.is_err() {
                drop(sources);
                panic!("a retained incoming transition must release the blocking pool slot");
            }
            assert_eq!(
                available.expect("pool slot available").expect("probe job"),
                7
            );
        }
        drop(sources);
    });
}
