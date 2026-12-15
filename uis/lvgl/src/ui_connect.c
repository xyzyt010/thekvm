#include "ui_connect.h"
#include "ui_pairing.h"
#include "ui_app.h"
#include "ui_widgets.h"
#include "theme_c.h"
#include "backend_stub.h"
#include <stdio.h>
#include <string.h>

/* Connect page (embedded in the app shell's page host).
 * backend_stub seam: scan/connect/role below are mock-state flips.
 * Real wiring: discover-lan / connect-discovered(i) / set-role(i) /
 * disconnect() from the Slint app map 1:1 onto these callbacks. */

typedef struct {
    lv_obj_t *device_dd;
    lv_obj_t *role_dd;
    lv_obj_t *role_note_lbl;
    lv_obj_t *scan_status_lbl;
    lv_obj_t *session_lbl;
    lv_obj_t *connect_btn;
    lv_obj_t *connect_btn_lbl;
    lv_obj_t *scan_btn;
    lv_timer_t *scan_timer;
    int scan_phase;
    lv_obj_t *scan_spinner;
    lv_obj_t *connect_spinner;
    int spinner_angle; /* tenths of a degree */
    lv_obj_t *self_lbl;
    lv_obj_t *self_dot;
    lv_obj_t *list_box;          /* Connected Computers rows */
    lv_obj_t *row_by_peer[8];    /* row object per nearby index, or NULL */
    int peer_connected[8];
    int pending_connect;         /* nearby index awaiting pairing answer */
    int connect_seq;             /* next Ctrl+Shift number for new rows */
} connect_state_t;

static connect_state_t st;

static const backend_peer_t *nearby_at(int idx, int *count)
{
    int n = 0;
    const backend_peer_t *arr = backend_stub_nearby(&n);
    if(count) *count = n;
    if(idx < 0 || idx >= n) return NULL;
    return &arr[idx];
}

static void set_connect_button(int is_disconnect)
{
    lv_label_set_text(st.connect_btn_lbl, is_disconnect ? "Disconnect" : "Connect");
    th_apply_button(st.connect_btn, is_disconnect ? TH_BTN_SECONDARY : TH_BTN_PRIMARY);
}

static void refresh_session_label(const char *extra)
{
    int idx = (int)lv_dropdown_get_selected(st.device_dd);
    const backend_peer_t *p = nearby_at(idx, NULL);
    char buf[192];
    if(st.peer_connected[idx]) {
        snprintf(buf, sizeof(buf), "Connected to %s | %s (mock link) %s",
                 p ? p->name : "?", p ? p->address : "", extra ? extra : "");
    } else {
        snprintf(buf, sizeof(buf), "Not connected | selected: %s %s",
                 p ? p->name : "?", extra ? extra : "");
    }
    lv_label_set_text(st.session_lbl, buf);
}

static void add_connected_row(int idx)
{
    const backend_peer_t *p = nearby_at(idx, NULL);
    if(!p || st.row_by_peer[idx]) return;
    st.row_by_peer[idx] = ui_widgets_peer_row(st.list_box, st.connect_seq++,
                                              p->name, p->address, 1);
}

static void remove_connected_row(int idx)
{
    if(idx >= 0 && idx < 8 && st.row_by_peer[idx]) {
        lv_obj_del(st.row_by_peer[idx]);
        st.row_by_peer[idx] = NULL;
    }
}

/* --- events ------------------------------------------------------------ */

/* SpinnerArc parity: an 18px comet arc rotating 3° per 16 ms tick
 * (Slint's SpinnerArc cadence). The arc is a full faint ring with a
 * 40° green indicator sweep; rotation is a transform on the object. */
static lv_obj_t *make_spinner(lv_obj_t *parent)
{
    lv_obj_t *slot = lv_obj_create(parent);
    th_apply_flat(slot);
    lv_obj_set_size(slot, 18, 18);
    lv_obj_clear_flag(slot, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_t *arc = lv_arc_create(slot);
    lv_obj_set_size(arc, 18, 18);
    lv_obj_set_pos(arc, 0, 0);
    lv_obj_set_style_line_color(arc, th_color(TH_HEX_BORDER_STRONG), LV_PART_MAIN);
    lv_obj_set_style_line_width(arc, 3, LV_PART_MAIN);
    lv_obj_set_style_line_color(arc, th_color(TH_HEX_GREEN), LV_PART_INDICATOR);
    lv_obj_set_style_line_width(arc, 3, LV_PART_INDICATOR);
    lv_arc_set_bg_angles(arc, 0, 360);
    lv_arc_set_range(arc, 0, 360);
    lv_arc_set_value(arc, 40);
    lv_obj_set_style_transform_pivot_x(arc, 9, 0);
    lv_obj_set_style_transform_pivot_y(arc, 9, 0);
    lv_obj_clear_flag(arc, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_flag(slot, LV_OBJ_FLAG_HIDDEN);
    return slot;
}

static void spinner_tick_cb(lv_timer_t *t)
{
    (void)t;
    st.spinner_angle = (st.spinner_angle + 30) % 3600;
    lv_obj_t *arcs[2] = { st.scan_spinner, st.connect_spinner };
    for(int i = 0; i < 2; i++) {
        if(arcs[i] && !lv_obj_has_flag(arcs[i], LV_OBJ_FLAG_HIDDEN)) {
            lv_obj_t *arc = lv_obj_get_child(arcs[i], 0);
            if(arc) lv_obj_set_style_transform_rotation(arc, st.spinner_angle, 0);
        }
    }
}

static void scan_timer_cb(lv_timer_t *t)
{
    (void)t;
    st.scan_phase++;
    const char *dots = st.scan_phase % 3 == 0 ? "..." : (st.scan_phase % 3 == 1 ? "." : "..");
    char buf[160];
    if(st.scan_phase >= 4) {
        lv_timer_del(st.scan_timer);
        st.scan_timer = NULL;
        int n = 0;
        backend_stub_nearby(&n);
        snprintf(buf, sizeof(buf), "-> %s", backend_stub_scan_text(n));
        lv_label_set_text(st.scan_status_lbl, buf);
        if(st.scan_btn) {
            lv_obj_t *lbl = lv_obj_get_child(st.scan_btn, 0);
            if(lbl) lv_label_set_text(lbl, "Scan");
            lv_obj_clear_state(st.scan_btn, LV_STATE_DISABLED);
        }
        if(st.scan_spinner) lv_obj_add_flag(st.scan_spinner, LV_OBJ_FLAG_HIDDEN);
        ui_app_set_status("Scan complete (mock): nearby computers refreshed");
        return;
    }
    snprintf(buf, sizeof(buf), "Scanning your network%s", dots);
    lv_label_set_text(st.scan_status_lbl, buf);
}

static void scan_clicked(lv_event_t *e)
{
    (void)e;
    if(st.scan_timer) return;
    st.scan_phase = 0;
    if(st.scan_btn) {
        lv_obj_t *lbl = lv_obj_get_child(st.scan_btn, 0);
        if(lbl) lv_label_set_text(lbl, "Scanning");
        lv_obj_add_state(st.scan_btn, LV_STATE_DISABLED);
    }
    lv_label_set_text(st.scan_status_lbl, "Scanning your network.");
    if(st.scan_spinner) lv_obj_clear_flag(st.scan_spinner, LV_OBJ_FLAG_HIDDEN);
    st.scan_timer = lv_timer_create(scan_timer_cb, 450, NULL);
}

static void device_changed(lv_event_t *e)
{
    (void)e;
    int idx = (int)lv_dropdown_get_selected(st.device_dd);
    set_connect_button(st.peer_connected[idx] ? 1 : 0);
    refresh_session_label("");
    /* Self dot goes grey while we drive the selected peer. */
    ui_widgets_dot_set(st.self_dot, !st.peer_connected[idx]);
}

static void role_changed(lv_event_t *e)
{
    (void)e;
    int idx = (int)lv_dropdown_get_selected(st.role_dd);
    lv_label_set_text(st.role_note_lbl, backend_stub_role_explainer(idx));
    char buf[128];
    snprintf(buf, sizeof(buf), "Role: %s (mock, daemon would apply it now)", backend_stub_role_text(idx));
    ui_app_set_status(buf);
}

static void connect_clicked(lv_event_t *e)
{
    (void)e;
    int idx = (int)lv_dropdown_get_selected(st.device_dd);
    const backend_peer_t *p = nearby_at(idx, NULL);
    if(!p) return;

    if(st.peer_connected[idx]) {
        /* Disconnect (mock): drop the row, restore button/session. */
        st.peer_connected[idx] = 0;
        remove_connected_row(idx);
        set_connect_button(0);
        ui_widgets_dot_set(st.self_dot, 1);
        refresh_session_label("(disconnected)");
        ui_app_set_status("Disconnected from mock peer");
        return;
    }
    /* Connect goes through the pairing ceremony first, like the real app. */
    st.pending_connect = idx;
    ui_pairing_show(p->name, p->address, 0);
}

/* Pairing approved -> the button reads "Connecting…" (never a premature
 * "Disconnect") until the mock link settles, mirroring production. */
static void connect_settle_cb(lv_timer_t *t)
{
    lv_timer_del(t);
    if(st.connect_spinner) lv_obj_add_flag(st.connect_spinner, LV_OBJ_FLAG_HIDDEN);
    set_connect_button(1);
    refresh_session_label("");
}

/* --- pairing outcomes (from ui_pairing) -------------------------------- */

void ui_connect_on_pairing_allowed(void)
{
    int idx = st.pending_connect;
    const backend_peer_t *p = nearby_at(idx, NULL);
    if(!p) return;
    st.peer_connected[idx] = 1;
    add_connected_row(idx);
    lv_label_set_text(st.connect_btn_lbl, "Connecting\xE2\x80\xA6");
    th_apply_button(st.connect_btn, TH_BTN_SECONDARY);
    {
        char buf[160];
        snprintf(buf, sizeof(buf), "Connecting to %s\xE2\x80\xA6", p->name);
        lv_label_set_text(st.session_lbl, buf);
    }
    if(st.connect_spinner) lv_obj_clear_flag(st.connect_spinner, LV_OBJ_FLAG_HIDDEN);
    ui_widgets_dot_set(st.self_dot, 0);
    lv_timer_create(connect_settle_cb, 900, NULL);
}

void ui_connect_on_pairing_denied(void)
{
    int idx = st.pending_connect;
    const backend_peer_t *p = nearby_at(idx, NULL);
    char buf[160];
    snprintf(buf, sizeof(buf), "Pairing denied | %s did not approve (mock)", p ? p->name : "?");
    lv_label_set_text(st.session_lbl, buf);
}

void ui_connect_set_self_name(const char *name)
{
    char buf[160];
    snprintf(buf, sizeof(buf), "This computer | %s | %s", name, backend_stub_self_address());
    lv_label_set_text(st.self_lbl, buf);
}

/* --- build ------------------------------------------------------------- */

lv_obj_t *ui_connect_create(lv_obj_t *parent)
{
    memset(&st, 0, sizeof(st));
    lv_timer_create(spinner_tick_cb, 16, NULL);
    st.pending_connect = -1;
    st.connect_seq = 1; /* "0." is This computer; peers follow 1, 2 … */

    lv_obj_t *page = lv_obj_create(parent);
    lv_obj_set_style_bg_opa(page, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(page, 0, 0);
    lv_obj_set_size(page, lv_pct(100), lv_pct(100));
    lv_obj_set_flex_flow(page, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_style_pad_all(page, 12, 0);
    lv_obj_set_style_pad_row(page, 10, 0);
    lv_obj_set_scrollbar_mode(page, LV_SCROLLBAR_MODE_AUTO);

    /* ---- Nearby devices card ---------------------------------------- */
    lv_obj_t *card = th_card(page);
    lv_obj_set_width(card, lv_pct(100));
    /* Explicit height: LVGL flex auto-height under-measures cards whose
     * children wrap (labels at pct width), which clipped the dropdowns.
     * Children also get explicit heights for the same reason (the header
     * row otherwise measures ~90px tall and pushes everything down). */
    lv_obj_set_height(card, 240);

    lv_obj_t *head = th_flat(card);
    lv_obj_set_width(head, lv_pct(100));
    lv_obj_set_height(head, 36);
    th_label(head, "Nearby devices", th_font(20, TH_FONT_XBOLD), TH_HEX_TEXT);
    th_spacer(head);
    st.scan_spinner = make_spinner(head);
    lv_obj_t *scan = th_button(head, "Scan", TH_BTN_SECONDARY, 86, 36);
    st.scan_btn = scan;
    lv_obj_add_event_cb(scan, scan_clicked, LV_EVENT_CLICKED, NULL);

    st.scan_status_lbl = th_label(card, "-> 2 computers found | pick one, then Connect",
                                  th_font(13, TH_FONT_REGULAR), TH_HEX_FAINT);
    lv_obj_set_width(st.scan_status_lbl, lv_pct(100));
    lv_obj_set_height(st.scan_status_lbl, 20);
    lv_label_set_long_mode(st.scan_status_lbl, LV_LABEL_LONG_WRAP);

    /* Device dropdown (mock nearby list) */
    int n = 0;
    const backend_peer_t *nearby = backend_stub_nearby(&n);
    char opts[512];
    size_t used = 0;
    opts[0] = '\0';
    for(int i = 0; i < n; i++) {
        int w = snprintf(opts + used, sizeof(opts) - used, "%s%s | %s",
                         i ? "\n" : "", nearby[i].name, nearby[i].address);
        if(w > 0) used += (size_t)w;
        st.peer_connected[i] = nearby[i].connected;
    }
    st.device_dd = lv_dropdown_create(card);
    lv_dropdown_set_options(st.device_dd, opts);
    lv_dropdown_set_selected(st.device_dd, 0);
    lv_obj_set_width(st.device_dd, lv_pct(100));
    lv_obj_set_height(st.device_dd, 36);
    th_apply_dropdown(st.device_dd);
    lv_obj_add_event_cb(st.device_dd, device_changed, LV_EVENT_VALUE_CHANGED, NULL);

    /* Role dropdown + Connect/Disconnect on one row */
    lv_obj_t *row = th_flat(card);
    lv_obj_set_width(row, lv_pct(100));
    lv_obj_set_height(row, 36);
    lv_obj_set_style_pad_column(row, 12, 0);

    st.role_dd = lv_dropdown_create(row);
    lv_dropdown_set_options(st.role_dd, "Both ways\nServer\nClient");
    lv_dropdown_set_selected(st.role_dd, 0);
    lv_obj_set_size(st.role_dd, 140, 36);
    th_apply_dropdown(st.role_dd);
    lv_obj_add_event_cb(st.role_dd, role_changed, LV_EVENT_VALUE_CHANGED, NULL);

    th_spacer(row);
    st.connect_spinner = make_spinner(row);
    st.connect_btn = th_button(row, "Connect", TH_BTN_PRIMARY, 118, 36);
    st.connect_btn_lbl = lv_obj_get_child(st.connect_btn, 0);
    lv_obj_add_event_cb(st.connect_btn, connect_clicked, LV_EVENT_CLICKED, NULL);

    st.role_note_lbl = th_label(card, backend_stub_role_explainer(0),
                                th_font(13, TH_FONT_REGULAR), TH_HEX_FAINT);
    lv_obj_set_width(st.role_note_lbl, lv_pct(100));
    lv_obj_set_height(st.role_note_lbl, 40);
    lv_label_set_long_mode(st.role_note_lbl, LV_LABEL_LONG_WRAP);

    lv_obj_t *head_box = lv_obj_create(page);
    th_apply_flat(head_box);
    lv_obj_set_width(head_box, lv_pct(100));
    lv_obj_set_height(head_box, 34);
    lv_obj_set_flex_flow(head_box, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_style_pad_row(head_box, 2, 0);
    lv_obj_clear_flag(head_box, LV_OBJ_FLAG_SCROLLABLE);
    th_label(head_box, "Devices", th_font(20, TH_FONT_REGULAR), TH_HEX_TEXT);
    lv_obj_t *uline = lv_obj_create(head_box);
    th_apply_flat(uline);
    lv_obj_set_style_bg_color(uline, th_color(TH_HEX_GREEN), 0);
    lv_obj_set_style_bg_opa(uline, LV_OPA_COVER, 0);
    lv_obj_set_size(uline, 92, 2);
    lv_obj_clear_flag(uline, LV_OBJ_FLAG_SCROLLABLE);

    /* ---- This computer ---------------------------------------------- */
    lv_obj_t *self_row = th_flat(page);
    lv_obj_set_width(self_row, lv_pct(100));
    lv_obj_set_height(self_row, 40);
    lv_obj_set_style_pad_column(self_row, 8, 0);
    lv_obj_set_style_align(self_row, LV_ALIGN_CENTER, 0);

    st.self_dot = ui_widgets_dot_state(self_row, 1, 10);
    lv_obj_t *one = th_label(self_row, "0.", th_font(18, TH_FONT_BOLD), TH_HEX_MUTED);
    lv_obj_set_width(one, 28);
    char selfbuf[160];
    snprintf(selfbuf, sizeof(selfbuf), "This computer | %s | %s",
             backend_stub_self_name(), backend_stub_self_address());
    st.self_lbl = th_label(self_row, selfbuf, th_font(16, TH_FONT_REGULAR), TH_HEX_TEXT_2);

    /* ---- Devices ---------------------------------------------------- */
    st.list_box = lv_obj_create(page);
    th_apply_flat(st.list_box);
    lv_obj_set_flex_flow(st.list_box, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(st.list_box, lv_pct(100));
    lv_obj_set_height(st.list_box, LV_SIZE_CONTENT);
    lv_obj_set_style_pad_row(st.list_box, 2, 0);
    lv_obj_clear_flag(st.list_box, LV_OBJ_FLAG_SCROLLABLE);

    /* Seed rows for peers linked at startup (Office-PC in the mock). */
    int cn = 0;
    const backend_peer_t *conn = backend_stub_connected(&cn);
    for(int i = 0; i < cn; i++) {
        for(int j = 0; j < n; j++) {
            if(strcmp(conn[i].name, nearby[j].name) == 0) {
                st.row_by_peer[j] = ui_widgets_peer_row(st.list_box, st.connect_seq++,
                                                        conn[i].name, conn[i].address, 0);
            }
        }
    }
    if(cn == 0) {
        /* Keep the list from collapsing while empty, as in the real app. */
        th_label(st.list_box, "No computers connected yet", th_font(14, TH_FONT_REGULAR), TH_HEX_FAINT);
    }

    /* Session line + this computer's (mock) pairing code */
    st.session_lbl = th_label(page, "Not connected | selected: Studio-PC",
                              th_font(15, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    lv_obj_set_width(st.session_lbl, lv_pct(100));
    lv_label_set_long_mode(st.session_lbl, LV_LABEL_LONG_WRAP);

    /* The six-digit code itself lives in the pairing dialog (and behind
     * Manual control in the real app), matching the Slint app's default
     * Connect page, which does not show a standing code line. */

    return page;
}
