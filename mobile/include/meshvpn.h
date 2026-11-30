/* meshvpn for apps: the C interface of libmeshvpn_mobile.a (see mobile/src/lib.rs).
 * Strings returned are owned by the caller: free them with meshvpn_free. */
#ifndef MESHVPN_H
#define MESHVPN_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Called with every IP packet for the system (from meshvpn's thread). */
typedef void (*meshvpn_packet_cb)(void *ctx, const uint8_t *packet, size_t len);

/* Joins the network of `invite` as `name`, set up in folder `dir`. NULL: done; else the error. */
char *meshvpn_join(const char *dir, const char *invite, const char *name);
/* 1 if `dir` is set up. */
int meshvpn_joined(const char *dir);
/* Starts the node of `dir`; packets for the system go to `cb`. NULL: running; else the error. */
char *meshvpn_start(const char *dir, meshvpn_packet_cb cb, void *ctx);
/* An IP packet from the system (packetFlow.readPackets). */
void meshvpn_packet_in(const uint8_t *packet, size_t len);
/* JSON: ipv4, ipv4_prefix, ipv6, ipv6_prefix, mtu, dns, dns_domain - for the tunnel settings.
 * NULL if not running. */
char *meshvpn_tunnel_settings(void);
/* JSON as `meshvpn status --json`. NULL if not running. */
char *meshvpn_status(void);
/* Why it stopped or didn't start; NULL if nothing went wrong. */
char *meshvpn_last_error(void);
/* Stops the node (saves its state). */
void meshvpn_stop(void);
void meshvpn_free(char *s);

#ifdef __cplusplus
}
#endif
#endif
