use kithara::events::EventBus;

#[kithara::test(native)]
fn readme_stream_example() {
    let _bus = EventBus::new(16);
}
