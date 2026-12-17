#include "backend_stub.h"
#include <stddef.h>

/* backend_stub implementation: hardcoded mock rows (see header). */

static backend_peer_t nearby_peers[] = {
    { "Studio-PC",      "192.168.1.41:42110 | 100.80.29.41:42110", "7c:2e:91:04:aa:17", 0, 0 },
    { "Living-room-PC", "192.168.1.58:42110", "b4:11:0d:9e:52:c3", 0, 0 },
    { "Office-PC",      "192.168.1.66:42110", "e8:77:3a:10:5f:09", 1, 0 },
};

static backend_peer_t connected_peers[] = {
    { "Office-PC", "192.168.1.66:42110", "e8:77:3a:10:5f:09", 1, 0 },
};

void backend_stub_init(void)
{
    /* Mock: nothing to initialize. Real backend will open the daemon
     * IPC channel here and start discovery. */
}

const char *backend_stub_self_name(void)    { return "DESKTOP-STUDIO"; }
const char *backend_stub_self_address(void) { return "192.168.1.24:42110 | 100.80.29.24:42110"; }

const backend_peer_t *backend_stub_nearby(int *count)
{
    if(count) *count = (int)(sizeof(nearby_peers) / sizeof(nearby_peers[0]));
    return nearby_peers;
}

const backend_peer_t *backend_stub_connected(int *count)
{
    if(count) *count = (int)(sizeof(connected_peers) / sizeof(connected_peers[0]));
    return connected_peers;
}

const char *backend_stub_pairing_code(void)        { return "482913"; }
const char *backend_stub_pairing_code_spaced(void) { return "482 913"; }
const char *backend_stub_self_fingerprint(void)    { return "3f:9a:04:d1:88:be:12:6c"; }

const char *backend_stub_scan_text(int device_count)
{
    (void)device_count;
    return "2 computers found | mock scan";
}

const char *backend_stub_role_text(int role_index)
{
    switch(role_index) {
        case 1: return "Server";
        case 2: return "Client";
        default: return "Both ways";
    }
}

const char *backend_stub_role_explainer(int role_index)
{
    switch(role_index) {
        case 1:
            return "Server | only this computer drives the other; the other cannot take control here.";
        case 2:
            return "Client | only the other computer drives this one; this computer never drives out.";
        default:
            return "Both ways | each computer can drive the other; push the pointer past the shared edge to cross.";
    }
}
