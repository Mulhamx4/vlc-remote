import SwiftUI

/// The Settings window (⌘,).
struct SettingsView: View {
    @ObservedObject var model: AppModel
    private var showPassword: Bool { model.showPassword }

    var body: some View {
        Form {
            Section {
                Picker(model.t("language"), selection: Binding(get: { model.language }, set: { model.setLanguage($0) })) {
                    Text(model.t("lang_auto")).tag("auto")
                    Text("العربية").tag("ar")
                    Text("English").tag("en")
                }
            } footer: {
                Text(model.t("language_note")).font(.footnote).foregroundStyle(.secondary)
            }

            Section(model.t("friends_section")) {
                Toggle(isOn: Binding(get: { model.requireName }, set: { model.setRequireName($0) })) {
                    Text(model.t("name_required_title"))
                    Text(model.t("name_required_desc"))
                }
                Toggle(isOn: Binding(get: { model.allowTracks }, set: { model.setAllowTracks($0) })) {
                    Text(model.t("tracks_title"))
                    Text(model.t("tracks_desc"))
                }
            }

            Section {
                LabeledContent(model.t("vlc_password")) {
                    HStack(spacing: 6) {
                        Group {
                            if showPassword {
                                TextField("", text: $model.passwordDraft)
                            } else {
                                SecureField("", text: $model.passwordDraft)
                            }
                        }
                        .labelsHidden()
                        .font(.system(.body, design: .monospaced))
                        .frame(minWidth: 150)
                        .onSubmit { model.setVLCPassword(model.passwordDraft) }
                        .environment(\.layoutDirection, .leftToRight)
                        Button { model.showPassword.toggle() } label: {
                            Image(systemName: showPassword ? "eye.slash" : "eye")
                        }
                        .buttonStyle(.borderless)
                        .help(model.t(showPassword ? "hide" : "show"))
                    }
                }
                Button(model.t("open_folder")) { model.openSettingsFolder() }
            } header: {
                Text(model.t("advanced"))
            } footer: {
                Text(model.t("vlc_password_desc")).font(.footnote).foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .frame(width: 460)
        .fixedSize(horizontal: false, vertical: true)
        .navigationTitle(model.t("settings_title"))
        .onAppear { model.passwordDraft = model.vlcPassword }
        .onDisappear { model.setVLCPassword(model.passwordDraft) }
        .environment(\.layoutDirection, model.isArabic ? .rightToLeft : .leftToRight)
        .environment(\.locale, Locale(identifier: model.isArabic ? "ar" : "en"))
    }
}
