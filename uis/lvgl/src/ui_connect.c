#include "ui_connect.h"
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
    /* Custom role dropdown (Slint RoleDropdown parity): 140x36 pill with
     * a role glyph + label + animated chevron, opening a 340x214 popup
     * with caption rows on the top layer. */
    lv_obj_t *role_pill;
    lv_obj_t *role_icon[3];       /* pill glyph containers (both/up/down) */
    lv_obj_t *role_lbl;
    lv_obj_t *role_chev;          /* line obj; rotates 180deg when open */
    lv_obj_t *role_spinner;       /* pill "applying" donut slot */
    lv_obj_t *role_backdrop;      /* full-screen click-catcher, top layer */
    lv_obj_t *role_popup;         /* lazily built on the top layer */
    lv_obj_t *role_rows[3];
    lv_obj_t *role_checks[3];
    int role_idx;                 /* 0 both ways, 1 server, 2 client */
    int role_chev_angle;          /* tenths of a degree: 0 or 1800 */
    lv_timer_t *role_apply_timer;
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
    /* Inline pairing ceremonies (hidden unless pending). */
    lv_obj_t *outgoing_block, *outgoing_title;
    lv_obj_t *inpair_block, *inpair_title, *inpair_code, *inpair_cb;
    lv_obj_t *inlink_block, *inlink_title, *inlink_cb;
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
    lv_obj_t *arcs[3] = { st.scan_spinner, st.connect_spinner, st.role_spinner };
    for(int i = 0; i < 3; i++) {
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
        snprintf(buf, sizeof(buf), "\xE2\x86\x92 %s", backend_stub_scan_text(n));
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

/* --- custom role dropdown (Slint RoleDropdown + RoleRow parity) ---------
 * Pill: 140x36, radius 8, glyph at x=12 (16px), label 15px/600, chevron in
 * a 13px slot at x=width-25. Popup: 340x214 right-aligned under the pill
 * (clamped into the window), radius 11, pad 4 / spacing 2, three 68px
 * rows with icon box (22px, radius 6, hover fill), 15px name, 13px faint
 * caption and a check on the selected row. Picking shows the pill's
 * applying donut briefly, mirroring the daemon-apply state in Slint.
 * Arrow direction follows the pill semantics (Server = up/out you drive,
 * Client = down/in the peer drives you); Slint's popup passes its two
 * arrow icons swapped relative to its own pill, so the pill meaning wins. */

static lv_point_precise_t line_pool[256][3];
static int line_pool_n;

static lv_obj_t *add_line(lv_obj_t *parent, int32_t x, int32_t y,
                          const lv_point_precise_t *pts, uint32_t cnt,
                          uint32_t color_hex, int32_t width)
{
    lv_point_precise_t *slot = line_pool[line_pool_n++];
    int32_t maxx = 0, maxy = 0;
    for(uint32_t i = 0; i < cnt && i < 3; i++) {
        slot[i] = pts[i];
        if(slot[i].x > maxx) maxx = slot[i].x;
        if(slot[i].y > maxy) maxy = slot[i].y;
    }
    lv_obj_t *o = lv_line_create(parent);
    lv_line_set_points(o, slot, cnt);
    lv_obj_set_style_line_color(o, th_color(color_hex), LV_PART_MAIN);
    lv_obj_set_style_line_width(o, width, LV_PART_MAIN);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_pos(o, x, y);
    lv_obj_set_size(o, maxx + 2, maxy + 2);
    return o;
}

static void add_seg(lv_obj_t *parent, int32_t x1, int32_t y1, int32_t x2, int32_t y2)
{
    const lv_point_precise_t p[2] = { {x1, y1}, {x2, y2} };
    add_line(parent, 0, 0, p, 2, TH_HEX_TEXT_2, 2);
}

/* Role glyph by kind (0 both ways, 1 up/server, 2 down/client) inside a
 * 16px box (pill) or 22px box (popup row), drawn from the same path
 * coordinates as the Slint glyphs. */
static lv_obj_t *make_arrow(lv_obj_t *parent, int kind, int big)
{
    lv_obj_t *box = lv_obj_create(parent);
    th_apply_flat(box);
    lv_obj_clear_flag(box, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_clear_flag(box, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_size(box, big ? 22 : 16, big ? 22 : 16);
    if(big) {
        lv_obj_set_style_bg_color(box, th_color(TH_HEX_HOVER), 0);
        lv_obj_set_style_bg_opa(box, LV_OPA_COVER, 0);
        lv_obj_set_style_radius(box, 6, 0);
    }
    if(kind == 0) {
        if(big) {
            add_seg(box, 4, 8, 18, 8);   add_seg(box, 18, 8, 15, 5);
            add_seg(box, 18, 8, 15, 11); add_seg(box, 4, 14, 18, 14);
            add_seg(box, 4, 14, 7, 11);  add_seg(box, 4, 14, 7, 17);
        } else {
            add_seg(box, 2, 4, 14, 4);   add_seg(box, 14, 4, 12, 1);
            add_seg(box, 14, 4, 12, 7);  add_seg(box, 2, 12, 14, 12);
            add_seg(box, 2, 12, 4, 9);   add_seg(box, 2, 12, 4, 15);
        }
    } else if(kind == 1) {
        if(big) {
            add_seg(box, 11, 18, 11, 4); add_seg(box, 11, 4, 7, 8);
            add_seg(box, 11, 4, 15, 8);
        } else {
            add_seg(box, 8, 15, 8, 1);   add_seg(box, 8, 1, 4, 5);
            add_seg(box, 8, 1, 12, 5);
        }
    } else {
        if(big) {
            add_seg(box, 11, 4, 11, 18); add_seg(box, 11, 18, 7, 14);
            add_seg(box, 11, 18, 15, 14);
        } else {
            add_seg(box, 8, 1, 8, 15);   add_seg(box, 8, 15, 4, 11);
            add_seg(box, 8, 15, 12, 11);
        }
    }
    return box;
}

static const char *role_popup_caption(int idx)
{
    switch(idx) {
        case 1: return "Only this computer drives the other. The other computer can never take control here.";
        case 2: return "Only the other computer drives this one. This computer never drives out.";
        default: return "Each computer can drive the other. Push the pointer past the shared edge | control crosses either way.";
    }
}

static void refresh_role_rows(void)
{
    for(int i = 0; i < 3; i++) {
        if(!st.role_rows[i]) continue;
        int sel = (i == st.role_idx);
        lv_obj_set_style_bg_color(st.role_rows[i],
                                  th_color(TH_HEX_HOVER), 0);
        lv_obj_set_style_bg_opa(st.role_rows[i],
                                sel ? LV_OPA_COVER : LV_OPA_TRANSP, 0);
        /* Line widgets ignore generic object opa; width 0 hides cleanly
         * while the 11px check slot keeps occupying layout space. */
        if(st.role_checks[i])
            lv_obj_set_style_line_width(st.role_checks[i],
                                        sel ? 2 : 0, LV_PART_MAIN);
    }
}

static void chev_anim_cb(void *var, int32_t v)
{
    lv_obj_set_style_transform_rotation((lv_obj_t *)var, v, 0);
}

static void animate_chevron(int32_t to_tenths)
{
    if(!st.role_chev) return;
    lv_anim_t a;
    lv_anim_init(&a);
    lv_anim_set_var(&a, st.role_chev);
    lv_anim_set_exec_cb(&a, chev_anim_cb);
    lv_anim_set_values(&a, st.role_chev_angle, to_tenths);
    lv_anim_set_duration(&a, 200);
    lv_anim_set_path_cb(&a, lv_anim_path_ease_in_out);
    lv_anim_start(&a);
    st.role_chev_angle = to_tenths;
}

static void role_apply_cb(lv_timer_t *t)
{
    lv_timer_del(t);
    st.role_apply_timer = NULL;
    if(st.role_spinner) lv_obj_add_flag(st.role_spinner, LV_OBJ_FLAG_HIDDEN);
    if(st.role_icon[st.role_idx]) lv_obj_clear_flag(st.role_icon[st.role_idx], LV_OBJ_FLAG_HIDDEN);
    if(st.role_lbl) lv_obj_clear_flag(st.role_lbl, LV_OBJ_FLAG_HIDDEN);
    if(st.role_chev) lv_obj_clear_flag(st.role_chev, LV_OBJ_FLAG_HIDDEN);
    lv_label_set_text(st.role_lbl, backend_stub_role_text(st.role_idx));
    lv_label_set_text(st.role_note_lbl, backend_stub_role_explainer(st.role_idx));
    refresh_role_rows();
    char buf[128];
    snprintf(buf, sizeof(buf), "Role: %s (mock, daemon would apply it now)",
             backend_stub_role_text(st.role_idx));
    ui_app_set_status(buf);
}

static void role_pill_open_style(int open)
{
    if(!st.role_pill) return;
    lv_obj_set_style_bg_color(st.role_pill,
                              th_color(open ? TH_HEX_HOVER : TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(st.role_pill, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(st.role_pill,
                                  th_color(open ? TH_HEX_BORDER_STRONG : TH_HEX_BORDER), 0);
    if(st.role_chev)
        lv_obj_set_style_line_color(st.role_chev,
            th_color(open ? TH_HEX_TEXT_2 : TH_HEX_FAINT), LV_PART_MAIN);
}

static void close_role_popup(void)
{
    if(st.role_backdrop) lv_obj_add_flag(st.role_backdrop, LV_OBJ_FLAG_HIDDEN);
    if(st.role_popup) lv_obj_add_flag(st.role_popup, LV_OBJ_FLAG_HIDDEN);
    role_pill_open_style(0);
    animate_chevron(0);
}

static void pick_role(int idx)
{
    close_role_popup();
    st.role_idx = idx;
    /* Applying state: the donut takes the pill's content slot briefly,
     * until the (mock) daemon confirms the new role. */
    for(int k = 0; k < 3; k++)
        if(st.role_icon[k]) lv_obj_add_flag(st.role_icon[k], LV_OBJ_FLAG_HIDDEN);
    if(st.role_lbl) lv_obj_add_flag(st.role_lbl, LV_OBJ_FLAG_HIDDEN);
    if(st.role_chev) lv_obj_add_flag(st.role_chev, LV_OBJ_FLAG_HIDDEN);
    if(st.role_spinner) lv_obj_clear_flag(st.role_spinner, LV_OBJ_FLAG_HIDDEN);
    if(st.role_apply_timer) lv_timer_del(st.role_apply_timer);
    st.role_apply_timer = lv_timer_create(role_apply_cb, 600, NULL);
}

static void role_row_clicked(lv_event_t *e)
{
    pick_role((int)(intptr_t)lv_event_get_user_data(e));
}

static void role_backdrop_clicked(lv_event_t *e)
{
    (void)e;
    close_role_popup();
}

static void build_role_popup(void)
{
    lv_obj_t *top = lv_layer_top();

    st.role_backdrop = lv_obj_create(top);
    lv_obj_set_size(st.role_backdrop, lv_pct(100), lv_pct(100));
    lv_obj_set_style_bg_opa(st.role_backdrop, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(st.role_backdrop, 0, 0);
    lv_obj_set_style_pad_all(st.role_backdrop, 0, 0);
    lv_obj_clear_flag(st.role_backdrop, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_event_cb(st.role_backdrop, role_backdrop_clicked,
                        LV_EVENT_CLICKED, NULL);
    lv_obj_add_flag(st.role_backdrop, LV_OBJ_FLAG_HIDDEN);

    st.role_popup = lv_obj_create(top);
    lv_obj_set_size(st.role_popup, 400, 216);
    lv_obj_set_style_bg_color(st.role_popup, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(st.role_popup, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(st.role_popup, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_width(st.role_popup, 1, 0);
    lv_obj_set_style_radius(st.role_popup, 11, 0);
    lv_obj_set_style_shadow_width(st.role_popup, 0, 0);
    lv_obj_set_style_pad_all(st.role_popup, 4, 0);
    lv_obj_set_style_pad_row(st.role_popup, 2, 0);
    lv_obj_set_flex_flow(st.role_popup, LV_FLEX_FLOW_COLUMN);
    lv_obj_clear_flag(st.role_popup, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(st.role_popup, LV_OBJ_FLAG_HIDDEN);

    for(int i = 0; i < 3; i++) {
        lv_obj_t *row = lv_obj_create(st.role_popup);
        lv_obj_set_size(row, lv_pct(100), 68);
        lv_obj_set_style_bg_opa(row, LV_OPA_TRANSP, 0);
        lv_obj_set_style_border_width(row, 0, 0);
        lv_obj_set_style_radius(row, 8, 0);
        lv_obj_set_style_shadow_width(row, 0, 0);
        lv_obj_set_style_pad_all(row, 0, 0);
        lv_obj_set_style_pad_left(row, 5, 0);
        lv_obj_set_style_pad_right(row, 5, 0);
        lv_obj_set_style_pad_column(row, 4, 0);
        lv_obj_set_flex_flow(row, LV_FLEX_FLOW_ROW);
        lv_obj_set_style_align(row, LV_ALIGN_CENTER, 0);
        lv_obj_clear_flag(row, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_add_event_cb(row, role_row_clicked, LV_EVENT_CLICKED,
                            (void *)(intptr_t)i);
        st.role_rows[i] = row;

        /* Icon cell + 22px glyph box. */
        lv_obj_t *cell = lv_obj_create(row);
        th_apply_flat(cell);
        lv_obj_set_size(cell, 22, 68);
        lv_obj_clear_flag(cell, LV_OBJ_FLAG_CLICKABLE);
        lv_obj_clear_flag(cell, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_t *iconbox = make_arrow(cell, i, 1);
        lv_obj_align(iconbox, LV_ALIGN_CENTER, 0, 0);

        /* Name + caption column (flex-grows into the remaining width). */
        lv_obj_t *col = lv_obj_create(row);
        th_apply_flat(col);
        lv_obj_set_flex_flow(col, LV_FLEX_FLOW_COLUMN);
        lv_obj_set_style_pad_all(col, 0, 0);
        lv_obj_set_style_pad_row(col, 1, 0);
        lv_obj_set_flex_grow(col, 1);
        lv_obj_set_width(col, LV_SIZE_CONTENT);
        lv_obj_clear_flag(col, LV_OBJ_FLAG_CLICKABLE);
        lv_obj_clear_flag(col, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_t *rname = th_label(col, backend_stub_role_text(i),
                                   th_font(15, TH_FONT_SEMIBOLD), TH_HEX_TEXT);
        lv_obj_set_height(rname, 19);
        lv_obj_t *cap = th_label(col, role_popup_caption(i),
                                 th_font(13, TH_FONT_REGULAR), TH_HEX_FAINT);
        lv_obj_set_width(cap, lv_pct(100));
        /* Three caption lines must fit the 68px row (19 + 1 + 48). */
        lv_obj_set_style_text_line_space(cap, 1, 0);
        lv_obj_set_height(cap, 48);
        lv_label_set_long_mode(cap, LV_LABEL_LONG_WRAP);

        /* Check slot (11px), visible only on the selected row. */
        lv_obj_t *ccell = lv_obj_create(row);
        th_apply_flat(ccell);
        lv_obj_set_size(ccell, 11, 68);
        lv_obj_clear_flag(ccell, LV_OBJ_FLAG_CLICKABLE);
        lv_obj_clear_flag(ccell, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_t *cbox = lv_obj_create(ccell);
        th_apply_flat(cbox);
        lv_obj_clear_flag(cbox, LV_OBJ_FLAG_CLICKABLE);
        lv_obj_clear_flag(cbox, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_set_size(cbox, 11, 11);
        lv_obj_align(cbox, LV_ALIGN_CENTER, 0, 0);
        const lv_point_precise_t ck[3] = { {2, 6}, {5, 9}, {10, 3} };
        st.role_checks[i] = add_line(cbox, 0, 0, ck, 3, TH_HEX_FAINT, 2);
    }
    refresh_role_rows();
}

static void open_role_popup(void)
{
    if(!st.role_popup) build_role_popup();
    lv_obj_update_layout(st.role_pill);
    lv_area_t a;
    lv_obj_get_coords(st.role_pill, &a);
    lv_obj_t *scr = lv_screen_active();
    int32_t sw = lv_obj_get_width(scr);
    int32_t sh = lv_obj_get_height(scr);
    int32_t x = a.x2 - 400 + 1;   /* right-aligned under the pill */
    if(x < 8) x = 8;
    if(x + 400 > sw - 8) x = sw - 408;
    int32_t y = a.y2 + 6;
    if(y + 216 > sh - 8) y = a.y1 - 222;
    lv_obj_set_pos(st.role_backdrop, 0, 0);
    lv_obj_set_pos(st.role_popup, x, y);
    lv_obj_clear_flag(st.role_backdrop, LV_OBJ_FLAG_HIDDEN);
    lv_obj_clear_flag(st.role_popup, LV_OBJ_FLAG_HIDDEN);
    lv_obj_move_foreground(st.role_popup);
    role_pill_open_style(1);
    animate_chevron(1800);
}

static void role_pill_clicked(lv_event_t *e)
{
    (void)e;
    if(st.role_popup && !lv_obj_has_flag(st.role_popup, LV_OBJ_FLAG_HIDDEN))
        close_role_popup();
    else
        open_role_popup();
}

void ui_connect_open_role_popup(void)
{
    open_role_popup();
}

/* --- inline pairing ceremonies (Slint parity) ---------------------------
 * No modal anywhere: the outgoing code check, an incoming pairing and
 * an incoming link each render inline in the Connect page flow, and
 * both directions may be visible at once (the both-pressed-Connect
 * rendezvous must never deadlock into mutual blindness). The floating
 * banners in ui_app route into the same approve/deny handlers. */

static void hide_if(lv_obj_t *o) { if(o) lv_obj_add_flag(o, LV_OBJ_FLAG_HIDDEN); }
static void show_if(lv_obj_t *o) { if(o) lv_obj_clear_flag(o, LV_OBJ_FLAG_HIDDEN); }

void ui_connect_hide_outgoing(void) { hide_if(st.outgoing_block); }

void ui_connect_show_outgoing(const char *peer_name)
{
    char buf[160];
    snprintf(buf, sizeof(buf), "Does %s show this code?",
             (peer_name && peer_name[0]) ? peer_name : "the other computer");
    if(st.outgoing_title) lv_label_set_text(st.outgoing_title, buf);
    show_if(st.outgoing_block);
}

void ui_connect_show_incoming_pairing(const char *peer_name)
{
    char buf[160];
    snprintf(buf, sizeof(buf), "Incoming pairing | %s", peer_name ? peer_name : "");
    if(st.inpair_title) lv_label_set_text(st.inpair_title, buf);
    if(st.inpair_code) lv_label_set_text(st.inpair_code, backend_stub_pairing_code());
    show_if(st.inpair_block);
}

void ui_connect_show_incoming_link(const char *peer_name)
{
    char buf[160];
    snprintf(buf, sizeof(buf), "Link request | %s", peer_name ? peer_name : "");
    if(st.inlink_title) lv_label_set_text(st.inlink_title, buf);
    show_if(st.inlink_block);
}

void ui_connect_incoming_pairing_approved(void)
{
    hide_if(st.inpair_block);
    ui_app_hide_pairing_banner();
    if(st.pending_connect >= 0) ui_connect_on_pairing_allowed();
    else ui_app_set_status("Pairing approved (mock) | link established");
}

void ui_connect_incoming_pairing_denied(void)
{
    hide_if(st.inpair_block);
    ui_app_hide_pairing_banner();
    if(st.pending_connect >= 0) ui_connect_on_pairing_denied();
    else ui_app_set_status("Pairing denied (mock)");
}

void ui_connect_incoming_link_approved(void)
{
    hide_if(st.inlink_block);
    ui_app_hide_link_banner();
    ui_app_set_status("Link approved (mock)");
}

void ui_connect_incoming_link_denied(void)
{
    hide_if(st.inlink_block);
    ui_app_hide_link_banner();
    ui_app_set_status("Link denied (mock)");
}

static void outgoing_match_clicked(lv_event_t *e)
{
    (void)e;
    ui_connect_hide_outgoing();
    ui_connect_on_pairing_allowed();
}

static void outgoing_cancel_clicked(lv_event_t *e)
{
    (void)e;
    ui_connect_hide_outgoing();
    refresh_session_label("");
    ui_app_set_status("Pairing cancelled (mock)");
}

static void inpair_allow_clicked(lv_event_t *e) { (void)e; ui_connect_incoming_pairing_approved(); }
static void inpair_deny_clicked(lv_event_t *e)  { (void)e; ui_connect_incoming_pairing_denied(); }
static void inlink_allow_clicked(lv_event_t *e) { (void)e; ui_connect_incoming_link_approved(); }
static void inlink_deny_clicked(lv_event_t *e)  { (void)e; ui_connect_incoming_link_denied(); }

static lv_obj_t *ceremony_block(lv_obj_t *parent)
{
    lv_obj_t *b = lv_obj_create(parent);
    th_apply_flat(b);
    lv_obj_set_flex_flow(b, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(b, lv_pct(100));
    lv_obj_set_height(b, LV_SIZE_CONTENT);
    lv_obj_set_style_pad_all(b, 0, 0);
    lv_obj_set_style_pad_row(b, 6, 0);
    lv_obj_clear_flag(b, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(b, LV_OBJ_FLAG_HIDDEN);
    return b;
}

static void ceremony_buttons(lv_obj_t *parent, const char *primary,
                             const char *secondary, int32_t bw,
                             lv_event_cb_t pcb, lv_event_cb_t scb)
{
    lv_obj_t *row = th_flat(parent);
    lv_obj_set_width(row, lv_pct(100));
    lv_obj_set_height(row, 36);
    lv_obj_set_style_pad_column(row, 12, 0);
    lv_obj_set_flex_align(row, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_t *a = th_button(row, primary, TH_BTN_PRIMARY, bw, 36);
    lv_obj_add_event_cb(a, pcb, LV_EVENT_CLICKED, NULL);
    lv_obj_t *b2 = th_button(row, secondary, TH_BTN_SECONDARY, bw, 36);
    lv_obj_add_event_cb(b2, scb, LV_EVENT_CLICKED, NULL);
}

static lv_obj_t *ceremony_checkbox(lv_obj_t *parent)
{
    lv_obj_t *row = th_flat(parent);
    lv_obj_set_width(row, lv_pct(100));
    lv_obj_set_height(row, 28);
    th_spacer(row);
    lv_obj_t *cb = lv_checkbox_create(row);
    lv_checkbox_set_text(cb, "Auto-connect this computer next time");
    th_apply_checkbox(cb);
    lv_obj_add_state(cb, LV_STATE_CHECKED);
    th_spacer(row);
    return cb;
}

static lv_obj_t *ceremony_code(lv_obj_t *parent)
{
    lv_obj_t *c = th_label(parent, backend_stub_pairing_code(),
                           th_font(29, TH_FONT_XBOLD), TH_HEX_GREEN);
    lv_obj_set_style_text_letter_space(c, 6, 0);
    lv_obj_set_width(c, lv_pct(100));
    lv_obj_set_style_text_align(c, LV_TEXT_ALIGN_CENTER, 0);
    return c;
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
    /* Connect goes through the inline pairing ceremony first, like
     * the real app (no modal). */
    st.pending_connect = idx;
    ui_connect_show_outgoing(p->name);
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

/* --- pairing outcomes (inline ceremonies) ------------------------------ */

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
    snprintf(buf, sizeof(buf), "This computer \xE2\x80\x93 %s \xE2\x80\x93 %s", name, backend_stub_self_address());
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

    st.scan_status_lbl = th_label(card, "\xE2\x86\x92 2 computers found | pick one, then Connect",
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
        /* Slint discovery label: "name | both ways – ip:port". */
        int w = snprintf(opts + used, sizeof(opts) - used,
                         "%s%s | both ways \xE2\x80\x93 %s",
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
    lv_obj_set_flex_align(row, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    /* Custom role pill (140x36): glyph + name + chevron, Slint parity. */
    st.role_pill = lv_obj_create(row);
    lv_obj_set_size(st.role_pill, 140, 36);
    lv_obj_set_style_bg_color(st.role_pill, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(st.role_pill, LV_OPA_COVER, 0);
    lv_obj_set_style_bg_color(st.role_pill, th_color(TH_HEX_PANEL_RAISED), LV_STATE_PRESSED);
    lv_obj_set_style_border_color(st.role_pill, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_color(st.role_pill, th_color(TH_HEX_ACCENT), LV_STATE_FOCUSED);
    lv_obj_set_style_border_width(st.role_pill, 1, 0);
    lv_obj_set_style_radius(st.role_pill, 8, 0);
    lv_obj_set_style_shadow_width(st.role_pill, 0, 0);
    lv_obj_set_style_pad_all(st.role_pill, 0, 0);
    lv_obj_clear_flag(st.role_pill, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(st.role_pill, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_event_cb(st.role_pill, role_pill_clicked, LV_EVENT_CLICKED, NULL);
    /* Keyboard parity with the Slint combobox: Tab-focusable, Enter toggles. */
    if(lv_group_get_default()) lv_group_add_obj(lv_group_get_default(), st.role_pill);

    for(int k = 0; k < 3; k++) {
        st.role_icon[k] = make_arrow(st.role_pill, k, 0);
        lv_obj_set_pos(st.role_icon[k], 12, 10);
        if(k) lv_obj_add_flag(st.role_icon[k], LV_OBJ_FLAG_HIDDEN);
    }
    st.role_lbl = th_label(st.role_pill, backend_stub_role_text(0),
                           th_font(15, TH_FONT_SEMIBOLD), TH_HEX_TEXT);
    lv_obj_set_pos(st.role_lbl, 35, 9);
    lv_obj_set_width(st.role_lbl, 72);
    lv_label_set_long_mode(st.role_lbl, LV_LABEL_LONG_CLIP);

    const lv_point_precise_t chev[3] = { {3, 5}, {6, 8}, {10, 5} };
    st.role_chev = add_line(st.role_pill, 115, 11, chev, 3, TH_HEX_FAINT, 2);
    lv_obj_set_size(st.role_chev, 13, 13);
    lv_obj_set_style_transform_pivot_x(st.role_chev, 6, 0);
    lv_obj_set_style_transform_pivot_y(st.role_chev, 6, 0);

    st.role_spinner = make_spinner(st.role_pill);
    lv_obj_align(st.role_spinner, LV_ALIGN_CENTER, 0, 0);
    st.role_idx = 0;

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
    lv_obj_set_flex_align(self_row, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    st.self_dot = ui_widgets_dot_state(self_row, 1, 10);
    lv_obj_t *one = th_label(self_row, "0.", th_font(18, TH_FONT_BOLD), TH_HEX_MUTED);
    lv_obj_set_width(one, 28);
    char selfbuf[160];
    snprintf(selfbuf, sizeof(selfbuf), "This computer \xE2\x80\x93 %s \xE2\x80\x93 %s",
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

    /* ---- Inline pairing ceremonies ------------------------------------ */
    st.outgoing_block = ceremony_block(page);
    st.outgoing_title = th_label(st.outgoing_block, "Does the other computer show this code?",
                                 th_font(15, TH_FONT_BOLD), TH_HEX_AMBER);
    lv_obj_set_width(st.outgoing_title, lv_pct(100));
    lv_label_set_long_mode(st.outgoing_title, LV_LABEL_LONG_WRAP);
    ceremony_code(st.outgoing_block);
    ceremony_buttons(st.outgoing_block, "Codes match", "Cancel", 110,
                     outgoing_match_clicked, outgoing_cancel_clicked);

    st.inpair_block = ceremony_block(page);
    st.inpair_title = th_label(st.inpair_block, "Incoming pairing | ",
                               th_font(15, TH_FONT_BOLD), TH_HEX_AMBER);
    lv_obj_set_width(st.inpair_title, lv_pct(100));
    lv_label_set_long_mode(st.inpair_title, LV_LABEL_LONG_WRAP);
    st.inpair_code = ceremony_code(st.inpair_block);
    ceremony_buttons(st.inpair_block, "Allow", "Deny", 96,
                     inpair_allow_clicked, inpair_deny_clicked);
    st.inpair_cb = ceremony_checkbox(st.inpair_block);

    st.inlink_block = ceremony_block(page);
    st.inlink_title = th_label(st.inlink_block, "Link request | ",
                               th_font(15, TH_FONT_BOLD), 0x6EE7B7);
    lv_obj_set_width(st.inlink_title, lv_pct(100));
    lv_label_set_long_mode(st.inlink_title, LV_LABEL_LONG_WRAP);
    ceremony_buttons(st.inlink_block, "Allow", "Deny", 96,
                     inlink_allow_clicked, inlink_deny_clicked);
    st.inlink_cb = ceremony_checkbox(st.inlink_block);

    return page;
}
