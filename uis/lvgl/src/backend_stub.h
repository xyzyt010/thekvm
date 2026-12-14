#ifndef BACKEND_STUB_H
#define BACKEND_STUB_H

/* =====================================================================
 * backend_stub - MOCK DATA ONLY (screens-only scope)
 *
 * This header is the single seam where the real daemon will be wired
 * in later. Today everything returns hardcoded sample data: no sockets,
 * no discovery, no pairing crypto. The eventual replacement is an IPC
 * client to kvm-daemon (same calls, real answers):
 *   backend_stub_scan()      -> daemon discovery results
 *   backend_stub_connect()   -> daemon pairing/connect request
 *   backend_stub_set_role()  -> daemon role config
 *   backend_stub_toggles()   -> persisted daemon/UI settings
 * UI code must only call the functions below, never the arrays directly
 * beyond reading the returned mock rows.
 * ===================================================================== */

typedef struct {
    const char *name;        /* e.g. "Studio-PC" */
    const char *address;     /* dial address, e.g. "192.168.1.41" */
    const char *fingerprint; /* mock device fingerprint */
    int connected;           /* live verified link right now */
    int driving;             /* this computer currently drives it */
} backend_peer_t;

void backend_stub_init(void);

/* This computer (mock identity shown on Connect / Settings). */
const char *backend_stub_self_name(void);
const char *backend_stub_self_address(void);

/* Nearby (discovered) computers for the Connect dropdown, in order. */
const backend_peer_t *backend_stub_nearby(int *count);

/* Computers already linked at startup (Connected Computers list). */
const backend_peer_t *backend_stub_connected(int *count);

/* Six-digit verification code for the (mock) pairing ceremony. */
const char *backend_stub_pairing_code(void);        /* "482913" */
const char *backend_stub_pairing_code_spaced(void); /* "482 913" */
const char *backend_stub_self_fingerprint(void);

/* Mock actions: return a short status string for the UI status line. */
const char *backend_stub_scan_text(int device_count);
const char *backend_stub_role_text(int role_index);          /* 0 both, 1 server, 2 client */
const char *backend_stub_role_explainer(int role_index);

#endif /* BACKEND_STUB_H */
