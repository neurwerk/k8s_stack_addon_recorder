#import <Network/Network.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <netinet/in.h>
#include <string.h>

static const uint8_t *ip_bytes(const struct sockaddr *address) {
    if (address->sa_family == AF_INET) return (const uint8_t *)&((const struct sockaddr_in *)address)->sin_addr;
    return ((const struct sockaddr_in6 *)address)->sin6_addr.s6_addr;
}

// Reaching a public host, VPN, or localhost doesn't establish LAN permission.
static bool is_lan_peer(nw_connection_t connection) {
    nw_path_t path = nw_connection_copy_current_path(connection);
    if (!path) return false;
    __attribute__((objc_precise_lifetime)) nw_endpoint_t peer = nw_path_copy_effective_remote_endpoint(path);
    __attribute__((objc_precise_lifetime)) nw_endpoint_t local = nw_path_copy_effective_local_endpoint(path);
    const struct sockaddr *dst = peer ? nw_endpoint_get_address(peer) : NULL;
    const struct sockaddr *src = local ? nw_endpoint_get_address(local) : NULL;
    if (!src || !dst || src->sa_family != dst->sa_family ||
        (src->sa_family != AF_INET && src->sa_family != AF_INET6)) return false;
    size_t size = src->sa_family == AF_INET ? 4 : 16;
    if (!memcmp(ip_bytes(src), ip_bytes(dst), size)) return false;
    struct ifaddrs *interfaces;
    if (getifaddrs(&interfaces) != 0) return false;
    bool matched = false;
    for (struct ifaddrs *i = interfaces; i && !matched; i = i->ifa_next) {
        if (!(i->ifa_flags & IFF_BROADCAST) || !i->ifa_addr || !i->ifa_netmask ||
            i->ifa_addr->sa_family != src->sa_family || memcmp(ip_bytes(src), ip_bytes(i->ifa_addr), size)) continue;
        matched = true;
        for (size_t j = 0; j < size; j++) {
            if ((ip_bytes(src)[j] ^ ip_bytes(dst)[j]) & ip_bytes(i->ifa_netmask)[j]) { matched = false; break; }
        }
    }
    freeifaddrs(interfaces);
    return matched;
}

// Probe the configured endpoint only. No Bonjour discovery, credentials or audio.
// Called on a blocking worker, never the main thread that presents system UI.
int neurwerk_record_network_access(const char *host, const char *port) {
    nw_endpoint_t endpoint = nw_endpoint_create_host(host, port);
    nw_parameters_t tcp = nw_parameters_create_secure_tcp(
        NW_PARAMETERS_DISABLE_PROTOCOL, NW_PARAMETERS_DEFAULT_CONFIGURATION);
    nw_connection_t connection = nw_connection_create(endpoint, tcp);
    dispatch_queue_t queue = dispatch_queue_create("neurwerk-record.network-access", DISPATCH_QUEUE_SERIAL);
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block int result = 0;
    __weak nw_connection_t weak_connection = connection;
    nw_connection_set_queue(connection, queue);
    nw_connection_set_state_changed_handler(connection, ^(nw_connection_state_t state, nw_error_t error) {
        (void)error;
        if (state == nw_connection_state_ready) {
            result = is_lan_peer(weak_connection) ? 2 : 1;
            dispatch_semaphore_signal(done);
        } else if (state == nw_connection_state_waiting || state == nw_connection_state_failed) {
            nw_connection_t current = weak_connection;
            nw_path_t path = current ? nw_connection_copy_current_path(current) : NULL;
            result = path && nw_path_get_status(path) == nw_path_status_unsatisfied &&
                nw_path_get_unsatisfied_reason(path) == nw_path_unsatisfied_reason_local_network_denied ? -1 : 0;
            // While the system prompt is visible the path can change to ready.
            if (state == nw_connection_state_failed) dispatch_semaphore_signal(done);
        }
    });
    nw_connection_start(connection);
    dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC));
    __block int observed;
    dispatch_sync(queue, ^{
        observed = result;
        nw_connection_cancel(connection);
    });
    return observed;
}
