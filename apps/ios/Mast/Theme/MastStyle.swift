import SwiftUI

struct MastStyle {
    let controlRadius: CGFloat = 12, panelRadius: CGFloat = 14, chipRadius: CGFloat = 12, replySize: CGFloat = 15
    func ui(_ size: CGFloat) -> Font { .system(size: size) }
    func semibold(_ size: CGFloat) -> Font { .system(size: size, weight: .semibold) }
    func providerSymbol(_ chat: Chat) -> String { (chat.harness ?? "").lowercased().contains("claude") ? "sun.max.fill" : "sparkle" }
    var slate: Color { Color(red: 142/255, green: 164/255, blue: 184/255) }
    private func rgb(_ value: UInt) -> Color { Color(red: Double((value >> 16) & 255)/255, green: Double((value >> 8) & 255)/255, blue: Double(value & 255)/255) }
    func surface(_ scheme: ColorScheme) -> Color { rgb(scheme == .dark ? 0x060606 : 0xffffff) }
    func ink(_ scheme: ColorScheme) -> Color { rgb(scheme == .dark ? 0xe8e8ea : 0x303035) }
    func muted(_ scheme: ColorScheme) -> Color { rgb(scheme == .dark ? 0xa9a9ae : 0x62626a) }
    func action(_ scheme: ColorScheme) -> Color { rgb(scheme == .dark ? 0x8b7cf6 : 0x5b43e8) }
    func composer(_ scheme: ColorScheme) -> Color { rgb(scheme == .dark ? 0x343438 : 0xededf0) }
    func provider(_ chat: Chat, _ scheme: ColorScheme) -> Color {
        guard let model = chat.model, !model.trimmingCharacters(in: .whitespaces).isEmpty else { return muted(scheme) }
        let harness = (chat.harness ?? "").lowercased()
        if harness.contains("claude") { return rgb(scheme == .dark ? 0xfacc15 : 0xb45309) }
        if harness.contains("codex") { return rgb(scheme == .dark ? 0x4ade80 : 0x16a34a) }
        return rgb(scheme == .dark ? 0x60a5fa : 0x2563eb)
    }
    func relative(_ value: Double?) -> String { guard let value, value > 0 else { return "" }; return Date(timeIntervalSince1970: value / 1000).formatted(.relative(presentation: .named)) }
    func relativeISO(_ value: String?) -> String { guard let value else { return "" }; let parser = ISO8601DateFormatter(); parser.formatOptions = [.withInternetDateTime, .withFractionalSeconds]; return (parser.date(from: value) ?? ISO8601DateFormatter().date(from: value))?.formatted(.relative(presentation: .named)) ?? "" }
}
private struct MastStyleKey: EnvironmentKey { static let defaultValue = MastStyle() }
extension EnvironmentValues { var mastStyle: MastStyle { get { self[MastStyleKey.self] } set { self[MastStyleKey.self] = newValue } } }
