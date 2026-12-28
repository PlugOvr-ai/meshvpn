// The Packet Tunnel extension: iOS starts it when the VPN is switched on. It runs meshvpn's
// core (libmeshvpn_mobile.a) and passes IP packets between iOS and it.

import NetworkExtension
import os

private let log = Logger(subsystem: "ai.plugovr.meshvpn", category: "tunnel")

/// The core's string results: owned by us, freed here.
private func take(_ p: UnsafeMutablePointer<CChar>?) -> String? {
    guard let p else { return nil }
    defer { meshvpn_free(p) }
    return String(cString: p)
}

final class PacketTunnelProvider: NEPacketTunnelProvider {
    /// The node's folder: config, keys, state, log (the extension's own container).
    private var dir: String {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        let url = base.appendingPathComponent("meshvpn", isDirectory: true)
        try? FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        return url.path
    }

    override func startTunnel(options: [String: NSObject]?, completionHandler: @escaping (Error?) -> Void) {
        let conf = (protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration ?? [:]
        // Another join than the one this folder is from: the network left before (its keys, its
        // state) goes first. The mark is written before joining, so an invite is used once.
        if let join = conf["join"] as? String {
            let mark = URL(fileURLWithPath: self.dir).appendingPathComponent("join-id")
            if (try? String(contentsOf: mark, encoding: .utf8)) != join {
                try? FileManager.default.removeItem(atPath: self.dir)
                try? join.write(toFile: self.dir + "/join-id", atomically: true, encoding: .utf8)
            }
        }
        let dir = self.dir
        // First start: join with the invite the app saved in the VPN configuration.
        if meshvpn_joined(dir) == 0 {
            guard let invite = conf["invite"] as? String else {
                completionHandler(Self.error("no invite - join a network in the app first"))
                return
            }
            let name = conf["name"] as? String ?? "iphone"
            if let e = take(meshvpn_join(dir, invite, name)) {
                completionHandler(Self.error(e))
                return
            }
        }
        let ctx = Unmanaged.passUnretained(self).toOpaque()
        if let e = take(meshvpn_start(dir, { ctx, packet, len in
            guard let ctx, let packet, len > 0 else { return }
            let provider = Unmanaged<PacketTunnelProvider>.fromOpaque(ctx).takeUnretainedValue()
            let data = Data(bytes: packet, count: len)
            let proto = (packet[0] >> 4) == 6 ? AF_INET6 : AF_INET
            provider.packetFlow.writePackets([data], withProtocols: [NSNumber(value: proto)])
        }, ctx)) {
            completionHandler(Self.error(e))
            return
        }
        guard let json = take(meshvpn_tunnel_settings()),
              let s = try? JSONSerialization.jsonObject(with: Data(json.utf8)) as? [String: Any],
              let ip = s["ipv4"] as? String
        else {
            meshvpn_stop()
            completionHandler(Self.error("no tunnel settings"))
            return
        }
        let settings = NEPacketTunnelNetworkSettings(tunnelRemoteAddress: "127.0.0.1")
        let v4 = NEIPv4Settings(addresses: [ip], subnetMasks: ["255.192.0.0"])
        v4.includedRoutes = [NEIPv4Route(destinationAddress: "100.64.0.0", subnetMask: "255.192.0.0")]
        settings.ipv4Settings = v4
        if let ip6 = s["ipv6"] as? String {
            let v6 = NEIPv6Settings(addresses: [ip6], networkPrefixLengths: [64])
            v6.includedRoutes = [NEIPv6Route(destinationAddress: ip6, networkPrefixLength: 64)]
            settings.ipv6Settings = v6
        }
        // Only mesh names go to the core's DNS; everything else as before.
        let dns = NEDNSSettings(servers: [s["dns"] as? String ?? "100.100.100.100"])
        dns.matchDomains = [s["dns_domain"] as? String ?? "mesh"]
        settings.dnsSettings = dns
        if let mtu = s["mtu"] as? Int { settings.mtu = NSNumber(value: mtu) }
        setTunnelNetworkSettings(settings) { [weak self] err in
            if let err {
                log.error("tunnel settings: \(err.localizedDescription, privacy: .public)")
                meshvpn_stop()
                completionHandler(err)
                return
            }
            self?.readPackets()
            completionHandler(nil)
        }
    }

    /// iOS's packets into the core, for as long as the tunnel runs.
    private func readPackets() {
        packetFlow.readPackets { [weak self] packets, _ in
            for p in packets {
                p.withUnsafeBytes { b in
                    if let base = b.bindMemory(to: UInt8.self).baseAddress {
                        meshvpn_packet_in(base, b.count)
                    }
                }
            }
            self?.readPackets()
        }
    }

    override func stopTunnel(with reason: NEProviderStopReason, completionHandler: @escaping () -> Void) {
        meshvpn_stop()
        completionHandler()
    }

    /// The app asks: "status" -> the node's status as JSON.
    override func handleAppMessage(_ messageData: Data, completionHandler: ((Data?) -> Void)?) {
        let reply: String
        switch String(decoding: messageData, as: UTF8.self) {
        case "status":
            reply = take(meshvpn_status()) ?? "{\"error\":\"\(take(meshvpn_last_error()) ?? "not running")\"}"
        default:
            reply = "{}"
        }
        completionHandler?(Data(reply.utf8))
    }

    private static func error(_ text: String) -> NSError {
        log.error("\(text, privacy: .public)")
        return NSError(domain: "meshvpn", code: 1, userInfo: [NSLocalizedDescriptionKey: text])
    }
}
