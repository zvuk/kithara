#if os(iOS)
import Kithara
import SwiftUI

struct DemoOutputMeter: View {
    let openMeter: () throws -> OutputMeter
    let isActive: Bool
    let onError: (Error) -> Void
    @State private var levels: OutputLevels?
    @State private var reader: Task<Void, Never>?

    var body: some View {
        VStack(spacing: 3) {
            bar("Left output", peak: levels?.left ?? 0)
            bar("Right output", peak: levels?.right ?? 0)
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
                Rectangle().fill(Color.secondary.opacity(0.15))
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
        reader?.cancel()
        reader = nil
        levels = nil
        guard reading else { return }
        do {
            let meter = try openMeter()
            reader = Task { await read(meter) }
        } catch {
            onError(error)
        }
    }

    private func read(_ meter: OutputMeter) async {
        defer { meter.close() }
        let clock = ContinuousClock()
        let tick = Duration.milliseconds(34)
        var receivedAt = clock.now
        while !Task.isCancelled {
            let now = clock.now
            if let fresh = meter.poll() {
                levels = fresh
                receivedAt = now
            } else if receivedAt.duration(to: now) >= tick * 3 {
                levels = nil
            }
            try? await clock.sleep(for: tick)
        }
    }
}
#endif
