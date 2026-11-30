import NetworkExtension
import SwiftUI

struct ContentView: View {
    @EnvironmentObject var tunnel: Tunnel

    var body: some View {
        NavigationStack {
            Group {
                if !tunnel.loaded {
                    ProgressView()
                } else if tunnel.joined || tunnel.demo {
                    NetworkView()
                } else {
                    JoinView()
                }
            }
            .navigationTitle("meshvpn")
        }
    }
}

struct JoinView: View {
    @EnvironmentObject var tunnel: Tunnel
    @State private var invite = ""
    @State private var name = UIDevice.current.name
        .lowercased()
        .replacingOccurrences(of: "[^a-z0-9]+", with: "-", options: .regularExpression)
        .trimmingCharacters(in: CharacterSet(charactersIn: "-"))
    @State private var busy = false

    var body: some View {
        Form {
            Section {
                TextField("mesh1-…", text: $invite, axis: .vertical)
                    .lineLimit(3...6)
                    .font(.system(.footnote, design: .monospaced))
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                Button("Paste") { invite = UIPasteboard.general.string ?? invite }
            } header: {
                Text("Invite")
            } footer: {
                Text("On a node of the network: meshvpn invite")
            }
            Section("Name of this phone") {
                TextField("iphone", text: $name)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
            }
            if let p = tunnel.problem {
                Section { Text(p).foregroundStyle(.red) }
            }
            Section {
                Button {
                    busy = true
                    Task {
                        await tunnel.join(invite: invite, name: name)
                        busy = false
                    }
                } label: {
                    HStack {
                        Text("Join")
                        if busy { Spacer(); ProgressView() }
                    }
                }
                .disabled(invite.isEmpty || name.isEmpty || busy)
            }
        }
    }
}

struct NetworkView: View {
    @EnvironmentObject var tunnel: Tunnel
    @State private var confirmLeave = false

    var body: some View {
        List {
            Section {
                Toggle(isOn: Binding(get: { tunnel.on }, set: { tunnel.set(on: $0) })) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(tunnel.status.map { "\($0.name).mesh" } ?? "meshvpn").font(.headline)
                        Text(stateText).font(.caption).foregroundStyle(.secondary)
                    }
                }
                if let p = tunnel.problem {
                    Text(p).foregroundStyle(.red).font(.caption)
                }
            }
            if let s = tunnel.status {
                Section("Nodes") {
                    ForEach(s.peers.sorted { ($0.online ? 0 : 1, $0.name) < ($1.online ? 0 : 1, $1.name) }) { p in
                        NodeRow(name: p.name, ip: p.ip, online: p.online,
                                detail: p.online ? (p.path ?? "") : "offline", rtt: p.rtt_ms)
                    }
                }
                if let devices = s.lan_devices, !devices.isEmpty {
                    Section("Devices") {
                        ForEach(devices) { d in
                            NodeRow(name: d.name, ip: d.ip, online: d.online,
                                    detail: "via \(d.via)", rtt: nil)
                        }
                    }
                }
            }
            Section {
                Button("Leave network", role: .destructive) { confirmLeave = true }
            }
        }
        .confirmationDialog("This phone leaves the network and forgets it.", isPresented: $confirmLeave,
                            titleVisibility: .visible) {
            Button("Leave", role: .destructive) { Task { await tunnel.leave() } }
        }
    }

    private var stateText: String {
        switch tunnel.state {
        case .connected: return tunnel.status.map { "\($0.ip) · network \($0.network)" } ?? "connected"
        case .connecting: return "connecting…"
        case .reasserting: return "reconnecting…"
        case .disconnecting: return "disconnecting…"
        default: return "off"
        }
    }
}

struct NodeRow: View {
    let name: String
    let ip: String
    let online: Bool
    let detail: String
    let rtt: Double?

    var body: some View {
        HStack(spacing: 12) {
            Circle().fill(online ? Color.green : Color.gray.opacity(0.5)).frame(width: 9, height: 9)
            VStack(alignment: .leading, spacing: 2) {
                Text("\(name).mesh").font(.body)
                Text(detail).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            }
            Spacer()
            VStack(alignment: .trailing, spacing: 2) {
                Text(ip).font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                if let rtt { Text("\(Int(rtt)) ms").font(.caption2).foregroundStyle(.secondary) }
            }
        }
        .contextMenu {
            Button("Copy name") { UIPasteboard.general.string = "\(name).mesh" }
            Button("Copy address") { UIPasteboard.general.string = ip }
        }
    }
}
