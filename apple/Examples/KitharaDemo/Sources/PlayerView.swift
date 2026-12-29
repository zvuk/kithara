import Kithara
import SwiftUI

struct PlayerView: View {
    @StateObject private var model = PlayerViewModel()
    @FocusState private var isURLFocused: Bool
    @State private var pendingPlaylistId: String?
    @State private var confirmingPlaylistSwitch = false
    #if os(iOS)
    @Environment(\.scenePhase) private var scenePhase
    #endif

    var body: some View {
        VStack(spacing: 16) {
            HStack {
                Text("Kithara").font(.title.bold())
                Text("Demo").foregroundStyle(.secondary)
                Spacer()
                Text(model.backend.rawValue).font(.subheadline)
            }
            nowPlaying
            transport
            TabView {
                playlist.tabItem { Label("Playlist", systemImage: "music.note.list") }
                equalizer.tabItem { Label("Equalizer", systemImage: "slider.vertical.3") }
                crossfade.tabItem { Label("Crossfade", systemImage: "waveform.path") }
                settings.tabItem { Label("Settings", systemImage: "gearshape") }
            }
            if let error = model.errorMessage {
                Text(error).font(.callout).foregroundStyle(.red)
                    .accessibilityIdentifier("errorMessage")
            }
        }
        .padding(16)
        .tint(.kitharaGold)
        .frame(minWidth: 320, minHeight: 640)
        .confirmationDialog("Discard manual queue edits?", isPresented: $confirmingPlaylistSwitch, titleVisibility: .visible) {
            Button("Discard edits", role: .destructive) {
                let id = pendingPlaylistId
                pendingPlaylistId = nil
                if let id { model.selectPlaylist(id) }
            }
            Button("Cancel", role: .cancel) { pendingPlaylistId = nil }
        } message: {
            Text("Switching playlists discards tracks you added or removed.")
        }
    }

    private var nowPlaying: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(model.trackName).font(.headline).lineLimit(2)
                .accessibilityIdentifier("currentTrackName")
                .accessibilityValue(model.currentTrackUrl ?? "")
            if let subtitle = model.trackSubtitle {
                Text(subtitle).font(.subheadline).foregroundStyle(.secondary).lineLimit(1)
            }
            HStack {
                Text(model.isPlaying ? "Playing" : "Paused")
                #if os(iOS)
                if let player = model.kithara {
                    DemoOutputMeter(openMeter: player.openOutputMeter, isActive: scenePhase == .active) {
                        model.errorMessage = $0.localizedDescription
                    }
                    .id(ObjectIdentifier(player))
                }
                #endif
                Spacer()
                Text(model.appliedTempo.map { String(format: "%.1f BPM", $0) } ?? "Mix tempo unavailable")
                    .monospacedDigit()
                    .foregroundStyle(model.supportsDJ ? Color.primary : .secondary)
                    .accessibilityIdentifier("appliedTempo")
            }
            .font(.subheadline)
            if let variant = model.currentVariantLabel {
                Text("Applied quality: \(variant)").font(.subheadline).foregroundStyle(.secondary)
            }
            Text(model.syncLabel).font(.subheadline).foregroundStyle(.secondary)
                .accessibilityIdentifier("syncStatus")
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(16)
        .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 12))
    }

    private var transport: some View {
        VStack(spacing: 8) {
            Slider(value: Binding(get: { min(max(model.currentTime, 0), max(model.duration ?? 0, 1)) }, set: { if model.canSeek { model.currentTime = $0 } }), in: 0...max(model.duration ?? 0, 1)) { editing in
                if editing { model.onSeekStarted() } else { model.onSeekEnded(model.currentTime) }
            }
            .accessibilityLabel("Playback position")
            .accessibilityValue("\(model.formattedCurrentTime) of \(model.formattedDuration)")
            .accessibilityIdentifier("seekSlider")
            .availability(model.canSeek, "This item has no seekable timeline")
            HStack {
                Text(model.formattedCurrentTime).accessibilityIdentifier("currentTimeLabel").accessibilityValue(String(model.currentTime))
                Spacer()
                Text(model.formattedDuration).accessibilityIdentifier("durationLabel")
            }
            .font(.subheadline.monospacedDigit()).foregroundStyle(.secondary)
            HStack(spacing: 24) {
                Button(action: model.playPrev) { Image(systemName: "backward.end.fill") }
                    .accessibilityLabel("Previous track").disabled(model.currentTrackIndex <= 0)
                Button(action: model.togglePlayPause) { Image(systemName: model.isPlaying ? "pause.fill" : "play.fill").font(.title2) }
                    .accessibilityLabel(model.isPlaying ? "Pause" : "Play")
                    .accessibilityIdentifier("playPauseButton").disabled(model.playlist.isEmpty)
                Button(action: model.playNext) { Image(systemName: "forward.end.fill") }
                    .accessibilityLabel("Next track")
                    .accessibilityIdentifier("nextTrackButton").disabled(model.currentTrackIndex + 1 >= model.playlist.count)
                Button(action: model.stop) { Image(systemName: "stop.fill") }.accessibilityLabel("Stop")
            }
            .buttonStyle(.borderless)
            .controlSize(.large)
            .frame(minHeight: 44)
        }
    }

    private var playlist: some View {
        VStack(spacing: 16) {
            if let selected = model.availablePlaylists.first(where: { $0.id == model.selectedPlaylistId }) {
                Picker(selection: Binding(
                    get: { model.selectedPlaylistId },
                    set: { id in
                        guard id != model.selectedPlaylistId else { return }
                        if model.hasQueueEdits {
                            pendingPlaylistId = id
                            confirmingPlaylistSwitch = true
                            return
                        }
                        model.selectPlaylist(id)
                    }
                )) {
                    ForEach(model.availablePlaylists) { catalog in
                        Text(catalog.title).tag(catalog.id).accessibilityIdentifier("playlistOption_\(catalog.id)")
                    }
                } label: {
                    EmptyView()
                }
                .pickerStyle(.menu)
                .lineLimit(1)
                .minimumScaleFactor(0.8)
                .accessibilityIdentifier("playlistSelector")
                .accessibilityLabel("Playlist")
                .accessibilityValue(Text(verbatim: selected.title))
                .padding(.top, 16)
            }
            HStack(spacing: 8) {
                TextField("Audio URL", text: $model.urlText)
                    .focused($isURLFocused)
                    .textFieldStyle(.roundedBorder)
                    .autocorrectionDisabled()
                    .accessibilityIdentifier("urlInput")
                    .onSubmit { isURLFocused = false }
                    #if os(iOS)
                    .textInputAutocapitalization(.never)
                    .keyboardType(.URL)
                    .submitLabel(.done)
                    #endif
                Button("Add") { model.addTrack(); isURLFocused = false }
                    .accessibilityIdentifier("addTrackButton")
                    .disabled(model.urlText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
            .padding(.top, model.availablePlaylists.isEmpty ? 16 : 0)
            ScrollView {
                LazyVStack(spacing: 8) {
                    ForEach(Array(model.playlist.enumerated()), id: \.element.id) { index, entry in
                        HStack(spacing: 8) {
                            Button { model.selectTrack(entry.id) } label: {
                                HStack(spacing: 16) {
                                    Text(String(format: "%02d", index + 1)).monospacedDigit().foregroundStyle(.secondary)
                                    VStack(alignment: .leading, spacing: 8) {
                                        Text(entry.name).lineLimit(2)
                                        if let subtitle = entry.subtitle { Text(subtitle).font(.subheadline).foregroundStyle(.secondary).lineLimit(1) }
                                        if case .failed(let failure)? = entry.trackStatus {
                                            Text(failure.detail).font(.subheadline).foregroundStyle(.red).lineLimit(2)
                                        } else if entry.trackStatus == .slow {
                                            Text("Buffering").font(.subheadline).foregroundStyle(.secondary)
                                        } else if entry.trackStatus == .loading {
                                            Text("Preparing").font(.subheadline).foregroundStyle(.secondary)
                                        }
                                    }
                                    Spacer()
                                    if entry.id == model.currentTrackId { Image(systemName: "speaker.wave.2.fill") }
                                    else if index == model.currentTrackIndex + 1 { Text("Next").font(.subheadline).foregroundStyle(.secondary) }
                                }
                                .padding(16)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(entry.id == model.currentTrackId ? Color.kitharaGold.opacity(0.16) : Color.secondary.opacity(0.06), in: RoundedRectangle(cornerRadius: 8))
                            }
                            .buttonStyle(.plain)
                            .accessibilityIdentifier("trackRow_\(index)_\(entry.url)")
                            .accessibilityLabel(entry.subtitle.map { "\(entry.name), \($0)" } ?? entry.name)
                            .accessibilityValue(entry.id == model.currentTrackId ? "Current track" : index == model.currentTrackIndex + 1 ? "Next track" : "")
                            Button { model.removeTrack(entry.id) } label: { Image(systemName: "trash") }
                                .frame(width: 44, height: 44)
                                .accessibilityLabel("Remove \(entry.name)")
                        }
                    }
                    if model.playlist.isEmpty { Text("Add an audio URL to start").foregroundStyle(.secondary).padding(24) }
                }
            }
            .scrollDismissesKeyboard(.interactively)
        }
    }

    private var equalizer: some View {
        ScrollView {
            VStack(spacing: 16) {
                HStack { Text("Equalizer").font(.headline); Spacer(); Button("Reset", action: model.resetEq) }
                ForEach(model.eqGains.indices, id: \.self) { band in
                    VStack(alignment: .leading, spacing: 8) {
                        Text("\(bandLabel(band)) \u{00B7} \(model.eqGains[band], specifier: "%.1f") dB").font(.subheadline)
                        Slider(value: Binding(get: { model.eqGains[band] }, set: { model.setEqGain(band: band, db: $0) }), in: -24...6, step: 0.5)
                            .accessibilityLabel("Equalizer \(bandLabel(band))")
                            .accessibilityValue("\(model.eqGains[band], specifier: "%.1f") decibels")
                    }
                }
            }
            .padding(16)
            .availability(model.supportsDJ, "The AVPlayer adapter has no equalizer")
            if !model.supportsDJ { unavailable("The AVPlayer adapter has no equalizer") }
        }
    }

    private var isCutTransition: Bool { model.crossfadeDuration == 0 || !model.crossfadeEnabled }

    private var crossfade: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                Text("Mix transition").font(.headline)
                Text("\(model.outgoingTrackName ?? model.trackName) \u{2192} \(model.outgoingTrackName == nil ? model.nextTrackName : model.trackName)")
                    .font(.subheadline)
                    .accessibilityIdentifier("transitionParticipants")
                Text(model.syncLabel).font(.subheadline).foregroundStyle(.secondary)
                VStack(alignment: .leading, spacing: 8) {
                    Text("Mix tempo \u{00B7} \(model.tempoEdit, specifier: "%.1f") BPM")
                    Slider(value: Binding(get: { model.tempoEdit }, set: { model.setTempo($0) }), in: 60...200, step: 0.5)
                        .accessibilityLabel("Mix tempo").accessibilityValue("\(model.tempoEdit, specifier: "%.1f") BPM")
                }
                .availability(model.supportsDJ, "Mix tempo is unavailable in AVPlayer")
                crossfadeParameters
                    .availability(model.canConfigureCrossfade, model.supportsDJ ? "Crossfade is off; enable it in Settings" : "AVPlayer uses ordinary queue transitions")
            }
            .padding(16)
            if model.supportsDJ && !model.crossfadeEnabled { unavailable("Crossfade is off. Enable it in Settings to adjust the transition.") }
            if !model.supportsDJ { unavailable("AVPlayer uses ordinary queue transitions; mix tempo and crossfade are unavailable") }
        }
    }

    private var crossfadeParameters: some View {
        VStack(alignment: .leading, spacing: 16) {
            CrossfadeEnvelope(samples: model.gainCurve, isCut: isCutTransition)
                .frame(height: 128)
                .accessibilityElement(children: .ignore)
                .accessibilityLabel("Crossfade outgoing and incoming gain")
                .accessibilityValue(isCutTransition ? "Instant cut" : "Pivot \(Int(model.crossfadePivot * 100)) percent")
                .accessibilityIdentifier("crossfadeEnvelope")
            HStack(spacing: 16) {
                Label { Text("Outgoing") } icon: {
                    Color.kitharaGold.frame(width: 24, height: 2)
                }
                Label { Text("Incoming") } icon: {
                    Path { path in
                        path.move(to: CGPoint(x: 0, y: 1))
                        path.addLine(to: CGPoint(x: 24, y: 1))
                    }
                    .stroke(.secondary, style: StrokeStyle(lineWidth: 2, dash: [8, 4]))
                    .frame(width: 24, height: 2)
                }
            }
            .font(.subheadline)
            VStack(alignment: .leading, spacing: 8) {
                Text("Crossfade \u{00B7} \(model.crossfadeDuration, specifier: "%.1f") seconds")
                Slider(value: Binding(get: { model.crossfadeDuration }, set: { model.setCrossfadeDuration($0) }), in: PlayerViewModel.crossfadeRange, step: 0.1)
                    .accessibilityLabel("Crossfade duration")
            }
            Picker("Gain curve", selection: Binding(get: { model.crossfadeCurve == .equalPower }, set: { model.setCrossfade(curve: $0 ? .equalPower : .linear) })) {
                Text("Linear").tag(false)
                Text("Equal power").tag(true)
            }
            .pickerStyle(.segmented).accessibilityLabel("Crossfade gain curve")
            VStack(alignment: .leading, spacing: 8) {
                Text("Curve depth \u{00B7} \(Int(model.crossfadeDepth * 100))%")
                Slider(value: Binding(get: { model.crossfadeDepth }, set: { model.setCrossfade(depth: $0) }), in: 0...1)
                    .accessibilityLabel("Crossfade curve depth")
            }
            VStack(alignment: .leading, spacing: 8) {
                Text("Pivot \u{00B7} \(Int(model.crossfadePivot * 100))%")
                Slider(value: Binding(get: { model.crossfadePivot }, set: { model.setCrossfade(pivot: $0) }), in: 0.01...0.99, step: 0.01)
                    .accessibilityLabel("Crossfade pivot")
            }
        }
    }

    private var settings: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 24) {
                Picker("Player", selection: Binding(get: { model.backend }, set: { model.setBackend($0) })) {
                    ForEach(DemoBackend.allCases) { Text($0.rawValue).tag($0) }
                }
                .pickerStyle(.segmented)
                .accessibilityIdentifier("backendPicker")
                Text("Changing player preserves the selected occurrence and seekable position, then pauses.").font(.subheadline).foregroundStyle(.secondary)
                VStack(alignment: .leading, spacing: 16) {
                    Toggle("Crossfade", isOn: Binding(get: { model.crossfadeEnabled }, set: { model.setCrossfadeEnabled($0) }))
                        .accessibilityIdentifier("crossfadeToggle")
                    Toggle("Beat synchronization", isOn: Binding(get: { model.syncRequested }, set: { model.setSync($0) }))
                        .accessibilityIdentifier("syncToggle")
                    Toggle("Key Lock", isOn: Binding(get: { model.keyLockRequested }, set: { model.setKeyLock($0) }))
                        .accessibilityIdentifier("keyLockToggle")
                    Text(model.keyLockApplied ? "Key Lock applied" : "Key Lock not applied").font(.subheadline).foregroundStyle(.secondary)
                }
                .availability(model.supportsDJ, "The AVPlayer adapter does not provide crossfade, beat synchronization or verified Key Lock")
                VStack(alignment: .leading, spacing: 8) {
                    Text("Playback speed").font(.headline)
                    Picker("Playback speed", selection: Binding(get: { model.selectedRate }, set: { model.setRate($0) })) {
                        ForEach(PlayerViewModel.availableRates, id: \.self) { Text(String(format: "%.2gx", $0)).tag($0) }
                    }
                    .pickerStyle(.segmented)
                }
                .availability(model.canChangeRate, "SYNC controls speed from the mix tempo")
                VStack(alignment: .leading, spacing: 16) {
                    Toggle("Mute", isOn: Binding(get: { model.isMuted }, set: { _ in model.toggleMute() }))
                    Slider(value: $model.volume, in: 0...1) { _ in model.commitVolume() }
                        .accessibilityLabel("Volume").accessibilityValue("\(Int(model.volume * 100)) percent")
                }
                VStack(alignment: .leading, spacing: 16) {
                    Text("HLS quality").font(.headline)
                    Button { model.setAbrMode(variantIndex: nil) } label: {
                        HStack { Text("Auto"); if model.abrIsAuto { Image(systemName: "checkmark") } }
                    }
                    .accessibilityAddTraits(model.abrIsAuto ? .isSelected : [])
                    ForEach(model.discoveredVariants, id: \.index) { variant in
                        let selected = !model.abrIsAuto && model.selectedVariantIndex == variant.index
                        Button { model.setAbrMode(variantIndex: variant.index) } label: {
                            HStack { Text(variant.label); if selected { Image(systemName: "checkmark") } }
                        }
                        .accessibilityAddTraits(selected ? .isSelected : [])
                    }
                    Text(model.currentVariantLabel.map { "Applied: \($0)" } ?? "No rendition applied").font(.subheadline).foregroundStyle(.secondary)
                }
                .availability(model.canChooseHlsQuality, model.supportsDJ ? "This item has no discovered HLS rendition ladder" : "AVPlayer chooses renditions automatically; exact manual selection is unavailable")
                if !model.supportsDJ { unavailable("Authenticated audio and custom HLS key decryption require Kithara") }
            }
            .padding(16)
        }
    }

    private func unavailable(_ reason: String) -> some View {
        Text(reason).font(.subheadline).foregroundStyle(.secondary).padding(16)
    }
    private func bandLabel(_ band: Int) -> String {
        let frequency = 30 * pow(600, Double(band) / Double(max(1, model.eqGains.count - 1)))
        return frequency >= 1000 ? String(format: "%.1f kHz", frequency / 1000) : String(format: "%.0f Hz", frequency)
    }
}

private struct CrossfadeEnvelope: View {
    let samples: [CrossfadeGains]
    let isCut: Bool
    var body: some View {
        Canvas { context, size in
            guard isCut || samples.count > 1 else { return }
            for incoming in [false, true] {
                var path = Path()
                if isCut {
                    let before = incoming ? size.height : 0
                    let after = incoming ? 0 : size.height
                    path.move(to: CGPoint(x: 0, y: before))
                    path.addLine(to: CGPoint(x: size.width / 2, y: before))
                    path.addLine(to: CGPoint(x: size.width / 2, y: after))
                    path.addLine(to: CGPoint(x: size.width, y: after))
                } else {
                    for (index, point) in samples.enumerated() {
                        let gain = incoming ? point.incoming : point.outgoing
                        let position = CGPoint(x: size.width * Double(index) / Double(samples.count - 1), y: size.height * (1 - Double(gain)))
                        if index == 0 { path.move(to: position) } else { path.addLine(to: position) }
                    }
                }
                context.stroke(path, with: .color(incoming ? .secondary : .kitharaGold), style: StrokeStyle(lineWidth: 2, dash: incoming ? [8, 4] : []))
            }
        }
    }
}

private extension View {
    func availability(_ supported: Bool, _ reason: String) -> some View {
        disabled(!supported).opacity(supported ? 1 : 0.4).accessibilityHint(supported ? "" : reason)
    }
}

extension Color {
    static let kitharaGold = Color(red: 0.733, green: 0.580, blue: 0.259)
}
