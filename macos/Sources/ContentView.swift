import SwiftUI

/// The main window: a native grouped form with the friends link, the player and the activity.
struct ContentView: View {
    @ObservedObject var model: AppModel

    var body: some View {
        Form {
            if let fatal = model.fatal {
                Section { NoteRow(kind: .err, text: fatal) }
            }
            LinkSection(model: model)
            PlayerSection(model: model)
            ActivitySection(model: model)
        }
        .formStyle(.grouped)
        .frame(minWidth: 420, idealWidth: 480, minHeight: 560, idealHeight: 760)
        .navigationTitle(model.t("title"))
        .navigationSubtitle(subtitle)
        .toolbar {
            ToolbarItemGroup(placement: .primaryAction) {
                Button { model.openPage() } label: { Label(model.t("open_page"), systemImage: "safari") }
                    .help(model.t("open_page"))
                    .disabled(!model.serverRunning)
                SettingsButton(title: model.t("open_settings"))
            }
        }
        .environment(\.layoutDirection, model.isArabic ? .rightToLeft : .leftToRight)
        .environment(\.locale, Locale(identifier: model.isArabic ? "ar" : "en"))
    }

    private var subtitle: String {
        if model.fatal != nil { return model.t("status_error") }
        return model.t(model.serverRunning ? "status_ready" : "status_starting")
    }
}

struct SettingsButton: View {
    let title: String

    var body: some View {
        if #available(macOS 14.0, *) {
            SettingsLink { Label(title, systemImage: "gearshape") }.help(title)
        } else {
            Button {
                NSApp.sendAction(Selector(("showSettingsWindow:")), to: nil, from: nil)
            } label: { Label(title, systemImage: "gearshape") }.help(title)
        }
    }
}

/// A coloured status line: symbol + text, with optional buttons under it.
struct NoteRow<Buttons: View>: View {
    let kind: NoteKind
    let text: String
    var busy = false
    @ViewBuilder var buttons: () -> Buttons

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label {
                Text(text).font(.callout).fixedSize(horizontal: false, vertical: true)
            } icon: {
                if busy { ProgressView().controlSize(.small) } else { Image(systemName: kind.symbol).foregroundStyle(color) }
            }
            buttons()
        }
    }

    private var color: Color {
        switch kind {
        case .info: return .accentColor
        case .ok: return .green
        case .warn: return .orange
        case .err: return .red
        }
    }
}

extension NoteRow where Buttons == EmptyView {
    init(kind: NoteKind, text: String, busy: Bool = false) {
        self.init(kind: kind, text: text, busy: busy) { EmptyView() }
    }
}

// MARK: - Friends link

struct LinkSection: View {
    @ObservedObject var model: AppModel
    private var justCopied: Bool { model.justCopied }

    var body: some View {
        Section {
            HStack(spacing: 8) {
                Image(systemName: "link").foregroundStyle(.secondary)
                Text(model.link ?? model.t("link_placeholder"))
                    .font(.system(.body, design: model.link == nil ? .default : .monospaced))
                    .foregroundStyle(model.link == nil ? .secondary : .primary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .textSelection(.enabled)
                Spacer(minLength: 8)
                Button {
                    model.copyLink()
                } label: {
                    Label(model.t(justCopied ? "copied" : "copy"), systemImage: justCopied ? "checkmark" : "doc.on.doc")
                }
                .disabled(model.link == nil)
                if let link = model.link, let url = URL(string: link) {
                    ShareLink(item: url) { Label(model.t("share"), systemImage: "square.and.arrow.up") }
                        .labelStyle(.iconOnly)
                        .help(model.t("share"))
                }
            }
            tunnelStatus
        } header: {
            Text(model.t("link_title"))
        }
    }

    @ViewBuilder private var tunnelStatus: some View {
        switch model.tunnel {
        case .starting:
            NoteRow(kind: .info, text: model.t("tunnel_starting"), busy: true)
        case .ready:
            NoteRow(kind: .ok, text: model.t(model.copiedAt != nil ? "tunnel_ready_copied" : "tunnel_ready"))
        case .missing:
            NoteRow(kind: .warn, text: model.t(model.hasBrew ? "tunnel_missing_brew" : "tunnel_missing")) {
                Button(model.t("install_cloudflared")) { model.installTunnel() }.buttonStyle(.borderedProminent)
            }
        case .installing(let mb):
            NoteRow(kind: .info, busy: true, text: installingText(mb))
        case .installFailed(let detail):
            NoteRow(kind: .err, text: model.t("tunnel_install_failed", ["detail": detail])) {
                Button(model.t("retry")) { model.installTunnel() }
            }
        case .failed(let detail):
            NoteRow(kind: .err, text: model.t("tunnel_failed", ["detail": detail])) {
                Button(model.t("retry")) { model.restartTunnel() }
            }
        case .installed:
            NoteRow(kind: .ok, text: model.t("tunnel_installed"))
        case .off:
            NoteRow(kind: .info, text: model.t("tunnel_off"))
        case .closed:
            NoteRow(kind: .err, text: model.t("tunnel_closed")) {
                Button(model.t("new_link")) { model.restartTunnel() }
            }
        }
    }

    private func installingText(_ mb: Int) -> String {
        if model.hasBrew { return model.t("tunnel_installing_brew") }
        return mb > 0 ? model.t("tunnel_installing_mb", ["mb": mb]) : model.t("tunnel_installing")
    }
}

private extension NoteRow where Buttons == EmptyView {
    init(kind: NoteKind, busy: Bool, text: String) { self.init(kind: kind, text: text, busy: busy) }
}

// MARK: - Player

struct PlayerSection: View {
    @ObservedObject var model: AppModel

    var body: some View {
        Section {
            HStack {
                Spacer()
                // AppKit's segmented control does not mirror itself, so the order is flipped for Arabic.
                Picker(model.t("player_title"), selection: Binding(get: { model.player }, set: { model.setPlayer($0) })) {
                    ForEach(model.isArabic ? [Player.vlc, .system] : [Player.system, .vlc], id: \.self) { player in
                        Text(player == .vlc ? "VLC" : model.t("player_system")).tag(player)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
                Spacer()
            }

            NowPlayingRow(model: model)

            if model.player == .system {
                Picker(model.t("control_label"), selection: pinnedBinding) {
                    Text(model.t("control_auto")).tag("")
                    ForEach(model.apps) { app in
                        Text(app.playing ? "▶︎ \(app.name)" : app.name).tag(app.id)
                    }
                    if let pinned = model.pinned, !model.apps.contains(where: { $0.id == pinned }) {
                        Text("\(pinned) \(model.t("control_missing"))").tag(pinned)
                    }
                }
            } else {
                HStack {
                    Button { model.pickVideo() } label: { Label(model.t("pick"), systemImage: "film") }
                    Spacer()
                }
                if let note = model.launch { launchNote(note) }
            }
        } header: {
            Text(model.t("player_title"))
        } footer: {
            if model.player == .system {
                Text(model.t("system_hint")).font(.footnote).foregroundStyle(.secondary)
            }
        }
    }

    private var pinnedBinding: Binding<String> {
        Binding(get: { model.pinned ?? "" }, set: { model.setPinned($0.isEmpty ? nil : $0) })
    }

    private func launchNote(_ note: LaunchNote) -> some View {
        var text = model.t(note.key, ["detail": note.detail ?? ""])
        if note.filesIgnored { text = model.t("launch_reused_files") + " " + text }
        let busy = ["launch_starting", "launch_opening", "launch_installing_vlc"].contains(note.key)
        return NoteRow(kind: note.kind, text: text, busy: busy) {
            if note.offerInstall {
                HStack {
                    if model.hasBrew {
                        Button(model.t("install_vlc")) { model.installVLC() }.buttonStyle(.borderedProminent)
                    }
                    Button(model.t("vlc_site")) { NSWorkspace.shared.open(URL(string: "https://www.videolan.org/vlc/")!) }
                }
            }
        }
    }
}

struct NowPlayingRow: View {
    @ObservedObject var model: AppModel

    var body: some View {
        let status = model.status
        VStack(spacing: 10) {
            HStack(spacing: 12) {
                artwork(status)
                VStack(alignment: .leading, spacing: 3) {
                    Text(title(status)).font(.headline).lineLimit(1).truncationMode(.tail)
                    Text(subtitle(status)).font(.subheadline).foregroundStyle(.secondary).lineLimit(1)
                }
                Spacer(minLength: 0)
                if status.ok {
                    Image(systemName: status.state == "playing" ? "play.fill" : "pause.fill")
                        .foregroundStyle(status.state == "playing" ? Color.accentColor : .secondary)
                        .imageScale(.large)
                }
            }
            // Media timelines read left to right in every language (Apple's guidelines).
            VStack(spacing: 4) {
                ProgressView(value: status.length > 0 ? min(1, status.time / status.length) : 0)
                    .progressViewStyle(.linear)
                HStack {
                    Text(formatTime(status.time))
                    Spacer()
                    Text(formatTime(status.length))
                }
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
            }
            .environment(\.layoutDirection, .leftToRight)
        }
        .padding(.vertical, 4)
    }

    @ViewBuilder private func artwork(_ status: PlayerStatus) -> some View {
        if let icon = model.icon(for: status) {
            Image(nsImage: icon).resizable().interpolation(.high).frame(width: 44, height: 44)
        } else {
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .fill(.quaternary)
                .frame(width: 44, height: 44)
                .overlay(Image(systemName: model.player == .vlc ? "film" : "music.note").foregroundStyle(.secondary))
        }
    }

    private func title(_ status: PlayerStatus) -> String {
        guard status.ok else { return model.player == .vlc ? "VLC" : model.t("player_system") }
        return status.title.isEmpty ? model.t("nothing_playing") : status.title
    }

    private func subtitle(_ status: PlayerStatus) -> String {
        guard status.ok else {
            let key = "err_\(status.error)"
            let text = model.t(key)
            return status.error.isEmpty ? "—" : (text == key ? model.t("err_offline") : text)
        }
        let state = model.t("state_\(status.state)")
        return status.source.isEmpty ? state : "\(status.source) · \(state)"
    }
}

func formatTime(_ seconds: Double) -> String {
    let total = max(0, Int(seconds))
    let h = total / 3600, m = total % 3600 / 60, s = total % 60
    return h > 0 ? String(format: "%d:%02d:%02d", h, m, s) : String(format: "%02d:%02d", m, s)
}

// MARK: - Activity

struct ActivitySection: View {
    @ObservedObject var model: AppModel

    var body: some View {
        Section {
            if model.log.isEmpty {
                Text(model.t("log_empty")).foregroundStyle(.secondary)
            } else {
                ForEach(model.log.prefix(30)) { entry in
                    HStack(spacing: 10) {
                        Image(systemName: Self.symbol(entry.action))
                            .foregroundStyle(Color.accentColor)
                            .frame(width: 20)
                        Text(entry.who.isEmpty ? model.t("someone") : entry.who).fontWeight(.medium).lineLimit(1)
                        Text(model.t("act_" + entry.action)).foregroundStyle(.secondary).lineLimit(1)
                        Spacer(minLength: 8)
                        Text(entry.time).font(.caption.monospacedDigit()).foregroundStyle(.tertiary)
                    }
                }
            }
        } header: {
            Text(model.t("log_title"))
        } footer: {
            Text(model.t("close_note")).font(.footnote).foregroundStyle(.secondary)
        }
    }

    static func symbol(_ action: String) -> String {
        switch action {
        case "play": return "play.fill"
        case "pause": return "pause.fill"
        case "back10": return "gobackward.10"
        case "back60": return "gobackward.60"
        case "fwd10": return "goforward.10"
        case "fwd60": return "goforward.60"
        case "vol_up": return "speaker.wave.3.fill"
        case "vol_down": return "speaker.wave.1.fill"
        case "next": return "forward.end.fill"
        case "prev": return "backward.end.fill"
        default: return "circle"
        }
    }
}
