import SwiftUI

@main
struct MeshVPNApp: App {
    @StateObject private var tunnel = Tunnel()

    var body: some Scene {
        WindowGroup {
            ContentView().environmentObject(tunnel)
        }
    }
}
