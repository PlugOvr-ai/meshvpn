// The VPN configuration (iOS settings) and the running extension's status.

import Foundation
import NetworkExtension
import UIKit

struct Peer: Identifiable, Decodable {
    var id: String { name }
    let name: String
    let ip: String
    let online: Bool
    let path: String?
    let rtt_ms: Double?
}

struct LanDevice: Identifiable, Decodable {
    var id: String { name }
    let name: String
    let ip: String
    let via: String
    let online: Bool
}

struct Status: Decodable {
    let name: String
    let network: String
    let ip: String
    let peers: [Peer]
    let lan_devices: [LanDevice]?
}

@MainActor
final class Tunnel: ObservableObject {
    @Published var manager: NETunnelProviderManager?
    @Published var state: NEVPNStatus = .invalid
    @Published var status: Status?
    @Published var problem: String?
    @Published var loaded = false

    private var timer: Timer?
    static let extensionID = "ai.plugovr.meshvpn.PacketTunnel"
    /// Sample data in the Simulator, where the extension can't run (MESHVPN_DEMO=1).
    let demo = ProcessInfo.processInfo.environment["MESHVPN_DEMO"] == "1"

    init() {
        if demo {
            loaded = true
            state = .connected
            status = Self.sample
            return
        }
        NotificationCenter.default.addObserver(forName: .NEVPNStatusDidChange, object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor in self?.refreshState() }
        }
        Task { await load() }
        timer = Timer.scheduledTimer(withTimeInterval: 3, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.poll() }
        }
    }

    var joined: Bool { manager != nil }
    var on: Bool { state == .connected || state == .connecting || state == .reasserting }

    func load() async {
        do {
            manager = try await NETunnelProviderManager.loadAllFromPreferences().first
        } catch {
            problem = error.localizedDescription
        }
        loaded = true
        refreshState()
    }

    /// Saves the VPN configuration with the invite; the extension joins on its first start.
    func join(invite: String, name: String) async {
        problem = nil
        let m = NETunnelProviderManager()
        let p = NETunnelProviderProtocol()
        p.providerBundleIdentifier = Self.extensionID
        p.serverAddress = "meshvpn"
        p.providerConfiguration = ["invite": invite.trimmingCharacters(in: .whitespacesAndNewlines), "name": name,
                                   "join": UUID().uuidString]
        m.protocolConfiguration = p
        m.localizedDescription = "meshvpn"
        m.isEnabled = true
        do {
            try await m.saveToPreferences()
            try await m.loadFromPreferences()
            manager = m
            try m.connection.startVPNTunnel()
        } catch {
            problem = error.localizedDescription
        }
        refreshState()
    }

    func set(on: Bool) {
        guard let m = manager else { return }
        problem = nil
        if on {
            do { try m.connection.startVPNTunnel() } catch { problem = error.localizedDescription }
        } else {
            m.connection.stopVPNTunnel()
        }
    }

    /// Forgets the network on this phone (the VPN configuration with it).
    func leave() async {
        guard let m = manager else { return }
        m.connection.stopVPNTunnel()
        try? await m.removeFromPreferences()
        manager = nil
        status = nil
    }

    private func refreshState() {
        state = manager?.connection.status ?? .invalid
        if !on { status = nil }
    }

    private func poll() {
        guard on, let session = manager?.connection as? NETunnelProviderSession else { return }
        try? session.sendProviderMessage(Data("status".utf8)) { [weak self] data in
            guard let data, let s = try? JSONDecoder().decode(Status.self, from: data) else { return }
            Task { @MainActor in self?.status = s }
        }
    }

    static let sample = Status(
        name: "iphone", network: "home", ip: "100.71.18.40",
        peers: [
            Peer(name: "nas", ip: "100.101.4.20", online: true, path: "direct UDP 192.168.1.20:7870", rtt_ms: 3),
            Peer(name: "desktop", ip: "100.122.144.177", online: true, path: "direct UDP [2a02:3100::92b2]:7870", rtt_ms: 21),
            Peer(name: "gpu-box", ip: "100.92.40.66", online: true, path: "relay via desktop", rtt_ms: 48),
            Peer(name: "old-laptop", ip: "100.83.55.140", online: false, path: nil, rtt_ms: nil),
        ],
        lan_devices: [
            LanDevice(name: "fritz-box", ip: "100.88.1.1", via: "desktop", online: true),
            LanDevice(name: "printer", ip: "100.88.7.9", via: "desktop", online: true),
        ])
}
