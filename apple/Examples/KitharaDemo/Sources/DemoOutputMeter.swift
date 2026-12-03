#if os(iOS)
import Kithara
import SwiftUI

struct DemoOutputMeter: View {
    let player: KitharaPlayer
    let isActive: Bool
    let onError: (Error) -> Void
    @State private var report: OutputMeterReport?
    @State private var reader: Task<Void, Never>?

    var body: some View {
        VStack(spacing: 3) {
            bar("Left output", peak: report?.left ?? 0)
            bar("Right output", peak: report?.right ?? 0)
        }
        .frame(width: 32)
        .onAppear { setReading(isActive) }
        .onChange(of: isActive) { setReading($0) }
        .onDisappear { setReading(false) }
    }

    private func bar(_ label: String, peak: Float) -> some View {
        let level = min(max(CGFloat(peak), 0), 1)
        return GeometryReader { geometry in
            ZStack(alignment: .leading) {
                Rectangle().fill(Color.kitharaBg)
                Rectangle().fill(Color.kitharaGold).frame(width: geometry.size.width * level)
            }
        }
        .frame(height: 4)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(Text(label))
        .accessibilityValue(Text(Double(level), format: .percent.precision(.fractionLength(0))))
    }

    private func setReading(_ reading: Bool) {
        guard reading != (reader != nil) else { return }
        if !reading {
            reader?.cancel()
            reader = nil
            report = nil
        }
        do {
            try player.setOutputMeterEnabled(reading)
        } catch {
            onError(error)
            return
        }
        if reading {
            reader = Task { await read() }
        }
    }

    private func read() async {
        let clock = ContinuousClock()
        let tick = Duration.milliseconds(34)
        var sequence: UInt64?
        var receivedAt = clock.now
        while !Task.isCancelled {
            let latest = player.outputMeter()
            let now = clock.now
            if let latest, latest.sequence != sequence {
                sequence = latest.sequence
                receivedAt = now
            }
            report = receivedAt.duration(to: now) < tick * 3 ? latest : nil
            try? await clock.sleep(for: tick)
        }
    }
}
#endif
