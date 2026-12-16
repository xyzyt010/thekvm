#include "ui_devices.h"
#include "ui_app.h"
#include "ui_widgets.h"
#include "theme_c.h"
#include "backend_stub.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>

/* Devices page: spatial arrangement grid + crossing edges + multi-node.
 * backend_stub seam: tiles/rows/toggles are mock; the real app feeds
 * live link state (powered/LED/driving) and grid placement from the
 * daemon. Clicking a tile or picker only previews the selection. */

/* Arrangement mesh (Slint ArrangementMesh parity): a 166px panel with
 * THIS PC and LINKED monitors at a 52px margin, 38px chevron buttons at
 * both edges, and the two crossing arrows landing exactly on the lit
 * edge bars (near/facing green at centre-y-11, far teal at centre-y+11;
 * edge-mode is hardwired Double in production). Either monitor drags:
 * the grabbed card tracks the pointer with no lag, the other previews
 * the swap once the centre crosses the middle, a ghost marks the
 * vacated slot and a magnetic target lights the landing slot; release
 * settles both cards into their slots over 200ms ease-in-out (the same
 * animation a chevron press or double-click swap uses). */
#define MESH_H    166
#define CARD_Y    32
#define CARD_W    160
#define CARD_H    118
#define MESH_MARG 52
#define NEAR_Y    70   /* CARD_Y + 49 - 11 */
#define FAR_Y     92   /* CARD_Y + 49 + 11 */

static lv_obj_t *mesh_panel, *mesh_local, *mesh_peer;
static lv_obj_t *mesh_ghost, *mesh_target;
static lv_obj_t *chev_l_btn, *chev_r_btn, *chev_l_glyph, *chev_r_glyph;
static lv_point_precise_t near_line_p[2], near_ha_p[3], near_hb_p[3];
static lv_point_precise_t far_line_p[2], far_ha_p[3], far_hb_p[3];
static int mesh_peer_right = 1;
static int mesh_drag_card = -1; /* 0 local, 1 peer */
static int mesh_drag_start_x, mesh_drag_dx, mesh_drag_moved;
static int mesh_drag_origin_x, mesh_preview;
static lv_timer_t *chev_flash_timer;

static int32_t mesh_W(void)
{
    return mesh_panel ? lv_obj_get_content_width(mesh_panel) : 0;
}
static int32_t slot_x_for(int right_side)
{
    return right_side ? mesh_W() - MESH_MARG - CARD_W : MESH_MARG;
}
static int32_t local_slot(void) { return slot_x_for(!mesh_peer_right); }
static int32_t peer_slot(void)  { return slot_x_for(mesh_peer_right); }

static void redraw_arrows(void);

static void anim_x_cb(void *var, int32_t v)
{
    lv_obj_set_x((lv_obj_t *)var, v);
    redraw_arrows();
}

static void anim_x(lv_obj_t *o, int32_t from, int32_t to)
{
    if(!o || from == to) { if(o) redraw_arrows(); return; }
    lv_anim_t a;
    lv_anim_init(&a);
    lv_anim_set_var(&a, o);
    lv_anim_set_exec_cb(&a, anim_x_cb);
    lv_anim_set_values(&a, from, to);
    lv_anim_set_duration(&a, 200);
    lv_anim_set_path_cb(&a, lv_anim_path_ease_in_out);
    lv_anim_start(&a);
}

static void set_arrow_head(lv_point_precise_t p[3], int32_t tip_x, int32_t y, int32_t dir)
{
    p[0].x = tip_x + dir * 5; p[0].y = y - 2;
    p[1].x = tip_x;           p[1].y = y;
    p[2].x = tip_x + dir * 5; p[2].y = y + 2;
}

static void redraw_arrows(void)
{
    if(!mesh_panel || !mesh_local || !mesh_peer) return;
    int32_t lx = lv_obj_get_x(mesh_local);
    int32_t px = lv_obj_get_x(mesh_peer);
    /* Bar centres: screen inset 7px + half the 3px bar. */
    int32_t our_l = lx + 8, our_r = lx + 151;
    int32_t peer_l = px + 8, peer_r = px + 151;
    int32_t n1 = mesh_peer_right ? our_r : our_l;
    int32_t n2 = mesh_peer_right ? peer_l : peer_r;
    int32_t f1 = mesh_peer_right ? our_l : our_r;
    int32_t f2 = mesh_peer_right ? peer_r : peer_l;
    int32_t nd = (n2 >= n1) ? 1 : -1;
    int32_t fd = (f2 >= f1) ? 1 : -1;
    near_line_p[0].x = n1; near_line_p[0].y = NEAR_Y;
    near_line_p[1].x = n2; near_line_p[1].y = NEAR_Y;
    set_arrow_head(near_ha_p, n1, NEAR_Y, nd);
    set_arrow_head(near_hb_p, n2, NEAR_Y, -nd);
    far_line_p[0].x = f1; far_line_p[0].y = FAR_Y;
    far_line_p[1].x = f2; far_line_p[1].y = FAR_Y;
    set_arrow_head(far_ha_p, f1, FAR_Y, fd);
    set_arrow_head(far_hb_p, f2, FAR_Y, -fd);
    lv_obj_invalidate(mesh_panel);
}

static void mesh_flip_to(int peer_right)
{
    if(peer_right == mesh_peer_right) return;
    mesh_peer_right = peer_right;
    ui_widgets_monitor_tile_set_edges(mesh_local, !peer_right, peer_right, 0, 0);
    ui_widgets_monitor_tile_set_edges(mesh_peer, 0, 0, peer_right, !peer_right);
    anim_x(mesh_local, lv_obj_get_x(mesh_local), local_slot());
    anim_x(mesh_peer, lv_obj_get_x(mesh_peer), peer_slot());
    ui_app_set_status(peer_right ? "Linked computer on the right (mock)"
                                  : "Linked computer on the left (mock)");
}

static void mesh_tile_events(lv_event_t *e)
{
    int idx = (int)(intptr_t)lv_event_get_user_data(e); /* 0 local, 1 peer */
    lv_obj_t *tile = (lv_obj_t *)lv_event_get_target(e);
    lv_event_code_t code = lv_event_get_code(e);
    lv_point_t pt;
    bool have_pt = false;
    lv_indev_t *indev = lv_indev_get_next(NULL);
    if(indev) { lv_indev_get_point(indev, &pt); have_pt = true; }
    int32_t W = mesh_W();
    int32_t slot_dist = W - 2 * MESH_MARG - CARD_W;

    if(code == LV_EVENT_PRESSED && have_pt) {
        mesh_drag_card = idx;
        mesh_drag_start_x = pt.x;
        mesh_drag_dx = 0; mesh_drag_moved = 0; mesh_preview = 0;
        mesh_drag_origin_x = lv_obj_get_x(tile);
        lv_obj_set_x(mesh_ghost, mesh_drag_origin_x);
        lv_obj_clear_flag(mesh_ghost, LV_OBJ_FLAG_HIDDEN);
        lv_obj_set_x(mesh_target, mesh_drag_origin_x);
        lv_obj_set_style_border_opa(mesh_target, 51, 0);
        lv_obj_clear_flag(mesh_target, LV_OBJ_FLAG_HIDDEN);
    } else if(code == LV_EVENT_PRESSING && have_pt && mesh_drag_card == idx) {
        int32_t lim = slot_dist + 24;
        int32_t dx = pt.x - mesh_drag_start_x;
        if(dx < -lim) dx = -lim;
        if(dx > lim) dx = lim;
        mesh_drag_dx = dx;
        if(abs(dx) > 6) mesh_drag_moved = 1;
        lv_obj_set_x(tile, mesh_drag_origin_x + dx);
        /* Preview + magnetic target from the centre-crossing rule. */
        int preview, land_right;
        if(idx == 1) {
            land_right = (peer_slot() + dx + CARD_W / 2 > W / 2);
            preview = (land_right != mesh_peer_right);
        } else {
            land_right = (local_slot() + dx + CARD_W / 2 > W / 2);
            preview = (land_right == mesh_peer_right);
        }
        if(preview != mesh_preview) {
            mesh_preview = preview;
            lv_obj_t *other = (idx == 1) ? mesh_local : mesh_peer;
            int32_t other_slot = preview ? mesh_drag_origin_x
                                         : ((idx == 1) ? local_slot() : peer_slot());
            anim_x(other, lv_obj_get_x(other), other_slot);
        }
        int32_t target_x = slot_x_for(land_right);
        lv_obj_set_x(mesh_target, target_x);
        lv_obj_set_style_border_opa(mesh_target,
            (target_x == mesh_drag_origin_x) ? 51 : LV_OPA_COVER, 0);
        redraw_arrows();
    } else if(code == LV_EVENT_RELEASED) {
        lv_obj_add_flag(mesh_ghost, LV_OBJ_FLAG_HIDDEN);
        lv_obj_add_flag(mesh_target, LV_OBJ_FLAG_HIDDEN);
        if(mesh_drag_card == idx) {
            if(mesh_drag_moved && mesh_preview) {
                int land_right;
                if(idx == 1) {
                    land_right = (peer_slot() + mesh_drag_dx + CARD_W / 2 > W / 2);
                    mesh_flip_to(land_right);
                } else {
                    land_right = (local_slot() + mesh_drag_dx + CARD_W / 2 > W / 2);
                    mesh_flip_to(!land_right);
                }
            } else if(mesh_drag_moved) {
                anim_x(tile, lv_obj_get_x(tile), mesh_drag_origin_x);
            }
            mesh_drag_card = -1;
            mesh_preview = 0;
        }
    } else if(code == LV_EVENT_DOUBLE_CLICKED) {
        mesh_flip_to(!mesh_peer_right);
    } else if(code == LV_EVENT_CLICKED) {
        if(mesh_drag_moved) { mesh_drag_moved = 0; return; }
        char buf[128];
        snprintf(buf, sizeof(buf), "Selected %s | drag sideways to move it, double-click to swap",
                 idx == 0 ? "THIS PC" : "LINKED");
        ui_app_set_status(buf);
    }
}

static void chev_flash_revert(lv_timer_t *t)
{
    lv_timer_del(t);
    chev_flash_timer = NULL;
    if(chev_l_glyph) lv_obj_set_style_line_color(chev_l_glyph, th_color(TH_HEX_FAINT), LV_PART_MAIN);
    if(chev_r_glyph) lv_obj_set_style_line_color(chev_r_glyph, th_color(TH_HEX_FAINT), LV_PART_MAIN);
}

static void chev_press(int side) /* 0 = left, 1 = right */
{
    lv_obj_t *g = side ? chev_r_glyph : chev_l_glyph;
    if(g) lv_obj_set_style_line_color(g, th_color(TH_HEX_GREEN), LV_PART_MAIN);
    if(chev_flash_timer) lv_timer_del(chev_flash_timer);
    chev_flash_timer = lv_timer_create(chev_flash_revert, 450, NULL);
    mesh_flip_to(side == 1);
}

static void chev_clicked(lv_event_t *e)
{
    chev_press((int)(intptr_t)lv_event_get_user_data(e));
}

static void mesh_layout(void)
{
    if(!mesh_panel) return;
    int32_t W = mesh_W();
    if(W <= 0) return;
    if(mesh_drag_card < 0) {
        lv_obj_set_x(mesh_local, local_slot());
        lv_obj_set_x(mesh_peer, peer_slot());
    }
    lv_obj_set_x(chev_r_btn, W - 38);
    uint32_t n = lv_obj_get_child_count(mesh_panel);
    for(uint32_t i = 0; i < n; i++) {
        lv_obj_t *c = lv_obj_get_child(mesh_panel, i);
        if(lv_obj_check_type(c, &lv_line_class))
            lv_obj_set_size(c, W, MESH_H);
    }
    redraw_arrows();
}

static void mesh_size_cb(lv_event_t *e)
{
    (void)e;
    mesh_layout();
}

/* ---- Allowed-devices rows with overflow menu (SET-06 parity) ----------
 * 48px bordered rows: index; name; 2px vertical separator; IP + cursor
 * dot; 32px 3-dot overflow at the far right opening a 220px popup menu
 * (View details / Device keys and fingerprint / Copy address / Rename /
 * Remove). Details expand in-row; Remove asks in-row with a red-bordered
 * confirm; Rename edits in a section editor below the list. Mock
 * backend: copy-address only reports status (no real clipboard write). */

typedef struct {
    lv_obj_t *card;
    lv_obj_t *index_lbl;
    lv_obj_t *name_lbl;
    lv_obj_t *overflow_btn;
    lv_obj_t *details;
    lv_obj_t *confirm;
    lv_obj_t *confirm_title;
    char name[64];
    char address[64];
    char fingerprint[96];
    int removed;
} allowed_row_t;

static allowed_row_t allowed_rows[8];
static int allowed_count;
static lv_obj_t *allowed_page;
static lv_obj_t *ov_menu, *ov_backdrop;
static int ov_peer = -1;
static lv_obj_t *rename_editor, *rename_area, *rename_save_btn;
static int rename_target = -1;

static void small_rect(lv_obj_t *parent, int32_t x, int32_t y, int32_t w, int32_t h,
                       uint32_t color_hex, int32_t radius)
{
    lv_obj_t *o = lv_obj_create(parent);
    th_apply_flat(o);
    lv_obj_set_style_bg_color(o, th_color(color_hex), 0);
    lv_obj_set_style_bg_opa(o, LV_OPA_COVER, 0);
    lv_obj_set_style_radius(o, radius, 0);
    lv_obj_set_size(o, w, h);
    lv_obj_set_pos(o, x, y);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_CLICKABLE);
}

static void ov_close(void)
{
    if(ov_backdrop) lv_obj_add_flag(ov_backdrop, LV_OBJ_FLAG_HIDDEN);
    if(ov_menu) lv_obj_add_flag(ov_menu, LV_OBJ_FLAG_HIDDEN);
}

static void details_toggle_for(int idx, int force_open)
{
    for(int i = 0; i < allowed_count; i++) {
        lv_obj_t *d = allowed_rows[i].details;
        if(!d) continue;
        if(i != idx) {
            lv_obj_add_flag(d, LV_OBJ_FLAG_HIDDEN);
        } else if(force_open) {
            lv_obj_clear_flag(d, LV_OBJ_FLAG_HIDDEN);
        } else if(lv_obj_has_flag(d, LV_OBJ_FLAG_HIDDEN)) {
            lv_obj_clear_flag(d, LV_OBJ_FLAG_HIDDEN);
        } else {
            lv_obj_add_flag(d, LV_OBJ_FLAG_HIDDEN);
        }
    }
}

static void ov_open(int idx);

static void ov_btn_clicked(lv_event_t *e)
{
    int idx = (int)(intptr_t)lv_event_get_user_data(e);
    if(ov_menu && !lv_obj_has_flag(ov_menu, LV_OBJ_FLAG_HIDDEN) && ov_peer == idx)
        ov_close();
    else
        ov_open(idx);
}

static void ov_backdrop_clicked(lv_event_t *e)
{
    (void)e;
    ov_close();
}

static void confirm_cancel_clicked(lv_event_t *e)
{
    int idx = (int)(intptr_t)lv_event_get_user_data(e);
    if(allowed_rows[idx].confirm)
        lv_obj_add_flag(allowed_rows[idx].confirm, LV_OBJ_FLAG_HIDDEN);
}

static void confirm_delete_clicked(lv_event_t *e)
{
    int idx = (int)(intptr_t)lv_event_get_user_data(e);
    allowed_row_t *r = &allowed_rows[idx];
    r->removed = 1;
    if(r->card) lv_obj_add_flag(r->card, LV_OBJ_FLAG_HIDDEN);
    int shown = 0;
    for(int i = 0; i < allowed_count; i++) {
        if(allowed_rows[i].removed) continue;
        shown++;
        char num[16];
        snprintf(num, sizeof(num), "%d.", shown);
        if(allowed_rows[i].index_lbl) lv_label_set_text(allowed_rows[i].index_lbl, num);
    }
    char buf[128];
    snprintf(buf, sizeof(buf), "Removed %s (mock)", r->name[0] ? r->name : "Unnamed computer");
    ui_app_set_status(buf);
}

static void rename_text_changed(lv_event_t *e)
{
    (void)e;
    const char *t = rename_area ? lv_textarea_get_text(rename_area) : "";
    int empty = (!t || !t[0]);
    if(rename_save_btn) {
        if(empty) lv_obj_add_state(rename_save_btn, LV_STATE_DISABLED);
        else      lv_obj_clear_state(rename_save_btn, LV_STATE_DISABLED);
    }
}

static void rename_cancel_clicked(lv_event_t *e)
{
    (void)e;
    if(rename_editor) lv_obj_add_flag(rename_editor, LV_OBJ_FLAG_HIDDEN);
    rename_target = -1;
}

static void rename_save_clicked(lv_event_t *e)
{
    (void)e;
    if(rename_target < 0 || rename_target >= allowed_count) return;
    const char *t = lv_textarea_get_text(rename_area);
    char name[64];
    snprintf(name, sizeof(name), "%s", t ? t : "");
    /* Trim like production (empty after trim refuses). */
    char *s = name;
    while(*s == ' ' || *s == '\t') s++;
    char *end = s + strlen(s);
    while(end > s && (end[-1] == ' ' || end[-1] == '\t')) *--end = '\0';
    if(!s[0]) {
        ui_app_set_status("Name cannot be empty.");
        return;
    }
    allowed_row_t *r = &allowed_rows[rename_target];
    snprintf(r->name, sizeof(r->name), "%s", s);
    if(r->name_lbl) lv_label_set_text(r->name_lbl, r->name);
    if(rename_editor) lv_obj_add_flag(rename_editor, LV_OBJ_FLAG_HIDDEN);
    rename_target = -1;
    char buf[128];
    snprintf(buf, sizeof(buf), "Renamed computer to %s", s);
    ui_app_set_status(buf);
}

static void ov_action(int act, int idx)
{
    allowed_row_t *r = &allowed_rows[idx];
    char buf[192];
    switch(act) {
        case 0: /* View details */
            details_toggle_for(idx, 0);
            break;
        case 1: /* Device keys and fingerprint */
            snprintf(buf, sizeof(buf), "Device keys | fingerprint %.16s… | full fingerprint in Devices details",
                     r->fingerprint);
            ui_app_set_status(buf);
            details_toggle_for(idx, 1);
            break;
        case 2: /* Copy address (mock: status only, no OS clipboard) */
            if(r->address[0]) {
                snprintf(buf, sizeof(buf), "Copied %s", r->address);
                ui_app_set_status(buf);
            } else {
                ui_app_set_status("No address recorded for that computer yet.");
            }
            break;
        case 3: /* Rename */
            rename_target = idx;
            if(rename_editor) {
                lv_textarea_set_text(rename_area, r->name);
                rename_text_changed(NULL);
                lv_obj_clear_flag(rename_editor, LV_OBJ_FLAG_HIDDEN);
            }
            break;
        case 4: /* Remove */
            if(r->confirm) {
                snprintf(buf, sizeof(buf), "Are you sure you want to remove %s?",
                         r->name[0] ? r->name : "Unnamed computer");
                if(r->confirm_title) lv_label_set_text(r->confirm_title, buf);
                if(r->details) lv_obj_add_flag(r->details, LV_OBJ_FLAG_HIDDEN);
                lv_obj_clear_flag(r->confirm, LV_OBJ_FLAG_HIDDEN);
            }
            break;
        default:
            break;
    }
}

static void ov_action_clicked(lv_event_t *e)
{
    int act = (int)(intptr_t)lv_event_get_user_data(e);
    int idx = ov_peer;
    ov_close();
    if(idx >= 0 && idx < allowed_count) ov_action(act, idx);
}

static void build_overflow_menu(void)
{
    lv_obj_t *top = lv_layer_top();
    ov_backdrop = lv_obj_create(top);
    lv_obj_set_size(ov_backdrop, lv_pct(100), lv_pct(100));
    lv_obj_set_style_bg_opa(ov_backdrop, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(ov_backdrop, 0, 0);
    lv_obj_set_style_pad_all(ov_backdrop, 0, 0);
    lv_obj_clear_flag(ov_backdrop, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_event_cb(ov_backdrop, ov_backdrop_clicked, LV_EVENT_CLICKED, NULL);
    lv_obj_add_flag(ov_backdrop, LV_OBJ_FLAG_HIDDEN);

    ov_menu = lv_obj_create(top);
    lv_obj_set_size(ov_menu, 220, 196);
    lv_obj_set_style_bg_color(ov_menu, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(ov_menu, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(ov_menu, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_width(ov_menu, 1, 0);
    lv_obj_set_style_radius(ov_menu, 11, 0);
    lv_obj_set_style_shadow_width(ov_menu, 0, 0);
    lv_obj_set_style_pad_all(ov_menu, 4, 0);
    lv_obj_set_style_pad_row(ov_menu, 2, 0);
    lv_obj_set_flex_flow(ov_menu, LV_FLEX_FLOW_COLUMN);
    lv_obj_clear_flag(ov_menu, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(ov_menu, LV_OBJ_FLAG_HIDDEN);

    const char *labels[5] = { "View details", "Device keys and fingerprint",
                              "Copy address", "Rename", "Remove" };
    for(int i = 0; i < 5; i++) {
        lv_obj_t *row = lv_obj_create(ov_menu);
        th_apply_flat(row);
        lv_obj_set_width(row, lv_pct(100));
        lv_obj_set_height(row, 36);
        lv_obj_set_style_radius(row, 8, 0);
        lv_obj_set_style_bg_color(row, th_color(TH_HEX_PANEL_RAISED), LV_STATE_PRESSED);
        lv_obj_set_style_pad_left(row, 12, 0);
        lv_obj_set_style_pad_top(row, 0, 0);
        lv_obj_set_flex_align(row, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        lv_obj_clear_flag(row, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_add_flag(row, LV_OBJ_FLAG_CLICKABLE);
        lv_obj_add_event_cb(row, ov_action_clicked, LV_EVENT_CLICKED, (void *)(intptr_t)i);
        if(lv_group_get_default()) lv_group_add_obj(lv_group_get_default(), row);
        lv_obj_t *mlbl = th_label(row, labels[i], th_font(15, TH_FONT_REGULAR),
                                  (i == 4) ? 0xF87171 : TH_HEX_TEXT);
        lv_obj_set_width(mlbl, lv_pct(100));
        lv_label_set_long_mode(mlbl, LV_LABEL_LONG_CLIP);
    }
}

static void ov_open(int idx)
{
    if(idx < 0 || idx >= allowed_count) return;
    ov_peer = idx;
    if(!ov_menu) build_overflow_menu();
    lv_obj_t *btn = allowed_rows[idx].overflow_btn;
    if(btn) lv_obj_update_layout(btn);
    lv_area_t a;
    lv_obj_get_coords(btn, &a);
    lv_obj_t *scr = lv_screen_active();
    int32_t sw = lv_obj_get_width(scr);
    int32_t sh = lv_obj_get_height(scr);
    int32_t x = a.x2 - 220;
    if(x < 8) x = 8;
    if(x + 220 > sw - 8) x = sw - 228;
    int32_t y = a.y2 + 8;
    if(y + 196 > sh - 8) y = a.y1 - 204;
    if(y < 8) y = 8;
    lv_obj_set_pos(ov_backdrop, 0, 0);
    lv_obj_set_pos(ov_menu, x, y);
    lv_obj_clear_flag(ov_backdrop, LV_OBJ_FLAG_HIDDEN);
    lv_obj_clear_flag(ov_menu, LV_OBJ_FLAG_HIDDEN);
    lv_obj_move_foreground(ov_menu);
}

void ui_devices_show_overflow(int idx)
{
    if(!allowed_page || idx < 0 || idx >= allowed_count) return;
    lv_obj_update_layout(allowed_page);
    lv_obj_scroll_to_view(allowed_rows[idx].card, LV_ANIM_OFF);
    ov_open(idx);
}

void ui_devices_show_details(int idx)
{
    if(idx < 0 || idx >= allowed_count) return;
    details_toggle_for(idx, 1);
    if(allowed_page) {
        lv_obj_update_layout(allowed_page);
        lv_obj_scroll_to_view(allowed_rows[idx].card, LV_ANIM_OFF);
    }
}

void ui_devices_show_confirm(int idx)
{
    if(idx < 0 || idx >= allowed_count) return;
    ov_action(4, idx);
    if(allowed_page) {
        lv_obj_update_layout(allowed_page);
        lv_obj_scroll_to_view(allowed_rows[idx].card, LV_ANIM_OFF);
    }
}

void ui_devices_open_rename(int idx)
{
    if(idx < 0 || idx >= allowed_count) return;
    ov_action(3, idx);
    if(allowed_page && rename_editor) {
        lv_obj_update_layout(allowed_page);
        lv_obj_scroll_to_view(rename_editor, LV_ANIM_OFF);
    }
}

static lv_obj_t *build_overflow_button(lv_obj_t *parent, int idx)
{
    lv_obj_t *b = lv_obj_create(parent);
    th_apply_flat(b);
    lv_obj_set_size(b, 32, 32);
    lv_obj_set_style_radius(b, 8, 0);
    lv_obj_set_style_bg_color(b, th_color(TH_HEX_PANEL_RAISED), LV_STATE_PRESSED);
    lv_obj_set_style_border_width(b, 0, 0);
    lv_obj_set_style_pad_all(b, 0, 0);
    lv_obj_clear_flag(b, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(b, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_event_cb(b, ov_btn_clicked, LV_EVENT_CLICKED, (void *)(intptr_t)idx);
    if(lv_group_get_default()) lv_group_add_obj(lv_group_get_default(), b);
    /* 3-dot glyph: 21px box centred in the 32px button, 5px dots. */
    for(int k = 0; k < 3; k++)
        small_rect(b, 13, 6 + k * 7, 5, 5, TH_HEX_TEXT_2, 2);
    return b;
}

static void build_allowed_row(lv_obj_t *parent, int idx, const backend_peer_t *p)
{
    allowed_row_t *r = &allowed_rows[idx];
    memset(r, 0, sizeof(*r));
    snprintf(r->name, sizeof(r->name), "%s", p->name ? p->name : "");
    snprintf(r->address, sizeof(r->address), "%s", p->address ? p->address : "");
    snprintf(r->fingerprint, sizeof(r->fingerprint), "%s",
             p->fingerprint ? p->fingerprint : "");

    r->card = lv_obj_create(parent);
    th_apply_flat(r->card);
    lv_obj_set_flex_flow(r->card, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(r->card, lv_pct(100));
    lv_obj_set_height(r->card, LV_SIZE_CONTENT);
    lv_obj_set_style_bg_color(r->card, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(r->card, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(r->card, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_width(r->card, 1, 0);
    lv_obj_set_style_radius(r->card, 10, 0);
    lv_obj_set_style_shadow_width(r->card, 0, 0);
    lv_obj_set_style_pad_all(r->card, 0, 0);
    lv_obj_clear_flag(r->card, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(r->card, LV_OBJ_FLAG_CLICKABLE);

    /* 48px anatomy row. */
    lv_obj_t *row = th_flat(r->card);
    lv_obj_set_width(row, lv_pct(100));
    lv_obj_set_height(row, 48);
    lv_obj_set_style_pad_left(row, 12, 0);
    lv_obj_set_style_pad_right(row, 2, 0);
    lv_obj_set_style_pad_column(row, 4, 0);
    lv_obj_set_flex_align(row, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_clear_flag(row, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(row, LV_OBJ_FLAG_CLICKABLE);

    char num[16];
    snprintf(num, sizeof(num), "%d.", idx + 1);
    r->index_lbl = th_label(row, num, th_font(22, TH_FONT_BOLD), TH_HEX_MUTED);
    lv_obj_set_width(r->index_lbl, 28);

    r->name_lbl = th_label(row, r->name[0] ? r->name : "Unnamed computer",
                           th_font(17, TH_FONT_SEMIBOLD), TH_HEX_TEXT);
    lv_label_set_long_mode(r->name_lbl, LV_LABEL_LONG_CLIP);

    /* SET-04 revised: centred en dash between name and IP (TinyTTF
     * system fonts carry U+2013; built-in Montserrat did not). */
    th_label(row, "\xE2\x80\x93", th_font(17, TH_FONT_SEMIBOLD), TH_HEX_MUTED);

    lv_obj_t *ipwrap = th_flat(row);
    lv_obj_set_height(ipwrap, 48);
    lv_obj_set_flex_grow(ipwrap, 1);
    lv_obj_set_style_pad_column(ipwrap, 6, 0);
    lv_obj_set_flex_align(ipwrap, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_clear_flag(ipwrap, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_t *ip = th_label(ipwrap, r->address[0] ? r->address : "—",
                            th_font(17, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    lv_label_set_long_mode(ip, LV_LABEL_LONG_CLIP);
    ui_widgets_dot_state(ipwrap, p->driving, 8);
    th_spacer(ipwrap);

    lv_obj_t *gap = th_flat(row);
    lv_obj_set_size(gap, 12, 1);

    r->overflow_btn = build_overflow_button(row, idx);

    /* Details expansion (hidden). */
    r->details = lv_obj_create(r->card);
    th_apply_flat(r->details);
    lv_obj_set_flex_flow(r->details, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(r->details, lv_pct(100));
    lv_obj_set_height(r->details, 88);
    lv_obj_set_style_bg_color(r->details, th_color(TH_HEX_PANEL_RAISED), 0);
    lv_obj_set_style_bg_opa(r->details, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(r->details, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_width(r->details, 1, 0);
    lv_obj_set_style_radius(r->details, 8, 0);
    lv_obj_set_style_pad_all(r->details, 10, 0);
    lv_obj_set_style_pad_row(r->details, 4, 0);
    lv_obj_clear_flag(r->details, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(r->details, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_flag(r->details, LV_OBJ_FLAG_HIDDEN);
    {
        char buf[160];
        lv_obj_t *la = th_label(r->details, "", th_font(15, TH_FONT_REGULAR), TH_HEX_TEXT_2);
        snprintf(buf, sizeof(buf), "Address | %s", r->address[0] ? r->address : "unknown");
        lv_label_set_text(la, buf);
        lv_obj_set_width(la, lv_pct(100));
        lv_obj_set_height(la, 20);
        lv_label_set_long_mode(la, LV_LABEL_LONG_WRAP);
        lv_obj_t *lf = th_label(r->details, "", th_font(13, TH_FONT_REGULAR), TH_HEX_MUTED);
        snprintf(buf, sizeof(buf), "Fingerprint | %s",
                 r->fingerprint[0] ? r->fingerprint : "unknown");
        lv_label_set_text(lf, buf);
        lv_obj_set_style_text_letter_space(lf, 1, 0);
        lv_obj_set_width(lf, lv_pct(100));
        lv_obj_set_height(lf, 36);
        lv_label_set_long_mode(lf, LV_LABEL_LONG_WRAP);
        lv_obj_t *lt = th_label(r->details, "Trust | Allowed",
                                th_font(15, TH_FONT_REGULAR), TH_HEX_FAINT);
        lv_obj_set_height(lt, 20);
    }

    /* Delete confirmation (hidden). */
    r->confirm = lv_obj_create(r->card);
    th_apply_flat(r->confirm);
    lv_obj_set_flex_flow(r->confirm, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(r->confirm, lv_pct(100));
    lv_obj_set_height(r->confirm, 136);
    lv_obj_set_style_bg_color(r->confirm, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(r->confirm, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(r->confirm, th_color(0xF87171), 0);
    lv_obj_set_style_border_width(r->confirm, 1, 0);
    lv_obj_set_style_radius(r->confirm, 10, 0);
    lv_obj_set_style_pad_all(r->confirm, 12, 0);
    lv_obj_set_style_pad_row(r->confirm, 8, 0);
    lv_obj_clear_flag(r->confirm, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(r->confirm, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_flag(r->confirm, LV_OBJ_FLAG_HIDDEN);
    r->confirm_title = th_label(r->confirm, "", th_font(15, TH_FONT_BOLD), TH_HEX_TEXT);
    lv_obj_set_width(r->confirm_title, lv_pct(100));
    lv_obj_set_height(r->confirm_title, 40);
    lv_label_set_long_mode(r->confirm_title, LV_LABEL_LONG_WRAP);
    lv_obj_t *csub = th_label(r->confirm,
        "This computer will no longer be allowed to connect automatically.",
        th_font(15, TH_FONT_REGULAR), TH_HEX_FAINT);
    lv_obj_set_width(csub, lv_pct(100));
    lv_obj_set_height(csub, 40);
    lv_label_set_long_mode(csub, LV_LABEL_LONG_WRAP);
    lv_obj_t *brow = th_flat(r->confirm);
    lv_obj_set_width(brow, lv_pct(100));
    lv_obj_set_height(brow, 36);
    lv_obj_set_style_pad_column(brow, 8, 0);
    lv_obj_set_flex_align(brow, LV_FLEX_ALIGN_END, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_t *bcancel = th_button(brow, "Cancel", TH_BTN_SECONDARY, 96, 36);
    lv_obj_add_event_cb(bcancel, confirm_cancel_clicked, LV_EVENT_CLICKED, (void *)(intptr_t)idx);
    lv_obj_t *bdel = th_button(brow, "Delete", TH_BTN_DANGER, 96, 36);
    lv_obj_add_event_cb(bdel, confirm_delete_clicked, LV_EVENT_CLICKED, (void *)(intptr_t)idx);
}

static void build_rename_editor(lv_obj_t *parent)
{
    rename_editor = lv_obj_create(parent);
    th_apply_flat(rename_editor);
    lv_obj_set_flex_flow(rename_editor, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(rename_editor, lv_pct(100));
    lv_obj_set_height(rename_editor, 132);
    lv_obj_set_style_bg_color(rename_editor, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(rename_editor, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(rename_editor, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_width(rename_editor, 1, 0);
    lv_obj_set_style_radius(rename_editor, 12, 0);
    lv_obj_set_style_pad_all(rename_editor, 12, 0);
    lv_obj_set_style_pad_row(rename_editor, 8, 0);
    lv_obj_clear_flag(rename_editor, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(rename_editor, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_flag(rename_editor, LV_OBJ_FLAG_HIDDEN);

    lv_obj_t *t = th_label(rename_editor, "Rename computer",
                           th_font(15, TH_FONT_BOLD), TH_HEX_TEXT);
    lv_obj_set_height(t, 20);
    rename_area = lv_textarea_create(rename_editor);
    lv_obj_set_size(rename_area, 320, 36);
    lv_textarea_set_placeholder_text(rename_area, "Friendly name");
    lv_textarea_set_one_line(rename_area, true);
    th_apply_textarea(rename_area);
    lv_obj_add_event_cb(rename_area, rename_text_changed, LV_EVENT_VALUE_CHANGED, NULL);

    lv_obj_t *brow = th_flat(rename_editor);
    lv_obj_set_width(brow, lv_pct(100));
    lv_obj_set_height(brow, 36);
    lv_obj_set_style_pad_column(brow, 8, 0);
    lv_obj_set_flex_align(brow, LV_FLEX_ALIGN_END, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_t *bcancel = th_button(brow, "Cancel", TH_BTN_SECONDARY, 96, 36);
    lv_obj_add_event_cb(bcancel, rename_cancel_clicked, LV_EVENT_CLICKED, NULL);
    rename_save_btn = th_button(brow, "Save", TH_BTN_PRIMARY, 96, 36);
    lv_obj_add_event_cb(rename_save_btn, rename_save_clicked, LV_EVENT_CLICKED, NULL);
    lv_obj_add_state(rename_save_btn, LV_STATE_DISABLED);
}

/* ---- Discovery sheet (Slint parity) -------------------------------------
 * Card below the allowed list: 46px radar icon (rings + sweeping comet
 * arc while scanning), found-count status, rescan button (donut while
 * scanning), close button, and tappable result rows. Mock scan settles
 * after ~1.8s into the stub nearby list. */

static lv_obj_t *disc_sheet, *disc_status, *disc_hint, *disc_rows;
static lv_obj_t *disc_comet, *disc_donut, *disc_glyph, *disc_comet_donut;
static lv_point_precise_t *disc_donut_p;
static lv_point_precise_t disc_comet_p[8];
static int disc_scanning;
static int disc_found_count;
static int disc_scanned_once;
static int disc_angle_tenths;
static int disc_donut_angle;
static int disc_scan_phase;
static lv_timer_t *disc_scan_timer;

static void disc_line(lv_obj_t *parent, int32_t x, int32_t y, int32_t w, int32_t h,
                      const lv_point_precise_t *pts, uint32_t cnt, uint32_t color)
{
    lv_obj_t *o = lv_line_create(parent);
    lv_line_set_points(o, pts, cnt);
    lv_obj_set_style_line_color(o, th_color(color), LV_PART_MAIN);
    lv_obj_set_style_line_width(o, 2, LV_PART_MAIN);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_pos(o, x, y);
    lv_obj_set_size(o, w, h);
}

static void disc_update_comet(void)
{
    if(!disc_comet) return;
    float base = (float)disc_angle_tenths / 10.0f * 0.0174533f;
    for(int k = 0; k < 8; k++) {
        float a = base + (float)k * 10.0f * 0.0174533f;
        disc_comet_p[k].x = (lv_coord_t)(20 + 19 * cosf(a));
        disc_comet_p[k].y = (lv_coord_t)(20 + 19 * sinf(a));
    }
    lv_obj_invalidate(disc_comet);
}

static void disc_update_donut(void)
{
    if(!disc_comet_donut || !disc_donut_p) return;
    float base = (float)disc_donut_angle / 10.0f * 0.0174533f;
    for(int k = 0; k < 5; k++) {
        float a = base + (float)k * 10.0f * 0.0174533f;
        disc_donut_p[k].x = (lv_coord_t)(16 + 7 * cosf(a));
        disc_donut_p[k].y = (lv_coord_t)(16 + 7 * sinf(a));
    }
    lv_obj_invalidate(disc_comet_donut);
}

static void disc_tick_cb(lv_timer_t *t)
{
    (void)t;
    if(!disc_scanning) return;
    disc_angle_tenths = (disc_angle_tenths + 140) % 3600;
    disc_donut_angle = (disc_donut_angle + 37) % 3600;
    disc_update_comet();
    disc_update_donut();
}

static void disc_row_clicked(lv_event_t *e)
{
    int idx = (int)(intptr_t)lv_event_get_user_data(e);
    int n = 0;
    const backend_peer_t *nearby = backend_stub_nearby(&n);
    char buf[128];
    snprintf(buf, sizeof(buf), "Connecting to %s (mock)",
             (idx >= 0 && idx < n) ? nearby[idx].name : "?");
    ui_app_set_status(buf);
    if(disc_sheet) lv_obj_add_flag(disc_sheet, LV_OBJ_FLAG_HIDDEN);
}

static void disc_refresh_header(void)
{
    if(disc_status) {
        if(disc_found_count == 0) {
            lv_label_set_text(disc_status, disc_scanning ? "" : "No devices found yet");
        } else if(disc_found_count == 1) {
            lv_label_set_text(disc_status, "1 device found");
        } else {
            char buf[64];
            snprintf(buf, sizeof(buf), "%d devices found", disc_found_count);
            lv_label_set_text(disc_status, buf);
        }
    }
    if(disc_hint) {
        if(!disc_scanning && disc_found_count == 0)
            lv_obj_clear_flag(disc_hint, LV_OBJ_FLAG_HIDDEN);
        else
            lv_obj_add_flag(disc_hint, LV_OBJ_FLAG_HIDDEN);
    }
    if(disc_donut) {
        if(disc_scanning) lv_obj_clear_flag(disc_donut, LV_OBJ_FLAG_HIDDEN);
        else              lv_obj_add_flag(disc_donut, LV_OBJ_FLAG_HIDDEN);
    }
    if(disc_glyph) {
        if(disc_scanning) lv_obj_add_flag(disc_glyph, LV_OBJ_FLAG_HIDDEN);
        else              lv_obj_clear_flag(disc_glyph, LV_OBJ_FLAG_HIDDEN);
    }
    if(disc_comet) {
        if(disc_scanning) lv_obj_clear_flag(disc_comet, LV_OBJ_FLAG_HIDDEN);
        else              lv_obj_add_flag(disc_comet, LV_OBJ_FLAG_HIDDEN);
    }
}

static void disc_populate(void)
{
    if(!disc_rows) return;
    lv_obj_clean(disc_rows);
    int n = 0;
    const backend_peer_t *nearby = backend_stub_nearby(&n);
    disc_found_count = n;
    for(int i = 0; i < n; i++) {
        lv_obj_t *row = lv_obj_create(disc_rows);
        th_apply_flat(row);
        lv_obj_set_width(row, lv_pct(100));
        lv_obj_set_height(row, 36);
        lv_obj_set_style_radius(row, 8, 0);
        lv_obj_set_style_bg_color(row, th_color(TH_HEX_PANEL_RAISED), LV_STATE_PRESSED);
        lv_obj_set_style_border_color(row, th_color(TH_HEX_BORDER), 0);
        lv_obj_set_style_border_width(row, 1, 0);
        lv_obj_set_style_pad_left(row, 10, 0);
        lv_obj_set_style_pad_right(row, 10, 0);
        lv_obj_set_flex_align(row, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        lv_obj_clear_flag(row, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_add_flag(row, LV_OBJ_FLAG_CLICKABLE);
        lv_obj_add_event_cb(row, disc_row_clicked, LV_EVENT_CLICKED, (void *)(intptr_t)i);
        if(lv_group_get_default()) lv_group_add_obj(lv_group_get_default(), row);
        char buf[128];
        snprintf(buf, sizeof(buf), "%s \xE2\x80\x93 %s", nearby[i].name, nearby[i].address);
        lv_obj_t *lbl = th_label(row, buf, th_font(15, TH_FONT_REGULAR), TH_HEX_TEXT_2);
        lv_obj_set_width(lbl, lv_pct(100));
        lv_label_set_long_mode(lbl, LV_LABEL_LONG_CLIP);
    }
}

static void disc_scan_timer_cb(lv_timer_t *t)
{
    lv_timer_del(t);
    disc_scan_timer = NULL;
    disc_scanning = 0;
    disc_scanned_once = 1;
    disc_populate();
    disc_refresh_header();
}

static void disc_start_scan(void)
{
    if(disc_scanning) return;
    disc_scanning = 1;
    disc_refresh_header();
    if(!disc_scan_timer)
        disc_scan_timer = lv_timer_create(disc_scan_timer_cb, 1800, NULL);
}

static void disc_open(int start_scan)
{
    if(!disc_sheet) return;
    lv_obj_clear_flag(disc_sheet, LV_OBJ_FLAG_HIDDEN);
    if(start_scan || !disc_scanned_once)
        disc_start_scan();
    else
        disc_refresh_header();
}

static void disc_close_clicked(lv_event_t *e)
{
    (void)e;
    if(disc_sheet) lv_obj_add_flag(disc_sheet, LV_OBJ_FLAG_HIDDEN);
}

static void disc_rescan_clicked(lv_event_t *e)
{
    (void)e;
    disc_start_scan();
}

static void disc_scan_btn_clicked(lv_event_t *e)
{
    (void)e;
    disc_open(1);
}

static void disc_plus_clicked(lv_event_t *e)
{
    (void)e;
    disc_open(0);
}

void ui_devices_open_discovery(int finished)
{
    if(!disc_sheet) return;
    lv_obj_clear_flag(disc_sheet, LV_OBJ_FLAG_HIDDEN);
    if(finished) {
        disc_scanning = 0;
        disc_scanned_once = 1;
        disc_populate();
        disc_refresh_header();
    } else {
        disc_start_scan();
    }
    if(allowed_page) {
        lv_obj_update_layout(allowed_page);
        lv_obj_scroll_to_view(disc_sheet, LV_ANIM_OFF);
    }
}

static lv_obj_t *build_radar_icon(lv_obj_t *parent)
{
    lv_obj_t *box = lv_obj_create(parent);
    th_apply_flat(box);
    lv_obj_set_size(box, 46, 46);
    lv_obj_set_style_pad_all(box, 0, 0);
    lv_obj_clear_flag(box, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(box, LV_OBJ_FLAG_CLICKABLE);

    struct { int32_t pos; int32_t size; int32_t opa; } rings[2] = {
        { 3, 40, 85 }, { 10, 26, 102 },
    };
    for(int i = 0; i < 2; i++) {
        lv_obj_t *r = lv_obj_create(box);
        th_apply_flat(r);
        lv_obj_set_style_bg_opa(r, LV_OPA_TRANSP, 0);
        lv_obj_set_style_border_color(r, th_color(TH_HEX_GREEN), 0);
        lv_obj_set_style_border_opa(r, (lv_opa_t)rings[i].opa, 0);
        lv_obj_set_style_border_width(r, 1, 0);
        lv_obj_set_style_radius(r, rings[i].size / 2, 0);
        lv_obj_set_size(r, rings[i].size, rings[i].size);
        lv_obj_set_pos(r, rings[i].pos, rings[i].pos);
        lv_obj_clear_flag(r, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_clear_flag(r, LV_OBJ_FLAG_CLICKABLE);
    }
    small_rect(box, 18, 18, 10, 10, 0xFFFFFF, 5);

    disc_comet = lv_line_create(box);
    lv_line_set_points_mutable(disc_comet, disc_comet_p, 8);
    lv_obj_set_style_line_color(disc_comet, th_color(TH_HEX_GREEN), LV_PART_MAIN);
    lv_obj_set_style_line_width(disc_comet, 2, LV_PART_MAIN);
    lv_obj_clear_flag(disc_comet, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_clear_flag(disc_comet, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_pos(disc_comet, 3, 3);
    lv_obj_set_size(disc_comet, 40, 40);
    lv_obj_add_flag(disc_comet, LV_OBJ_FLAG_HIDDEN);
    disc_update_comet();
    return box;
}

static void build_discovery_sheet(lv_obj_t *parent)
{
    disc_sheet = lv_obj_create(parent);
    th_apply_flat(disc_sheet);
    lv_obj_set_flex_flow(disc_sheet, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(disc_sheet, lv_pct(100));
    lv_obj_set_height(disc_sheet, LV_SIZE_CONTENT);
    lv_obj_set_style_bg_color(disc_sheet, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(disc_sheet, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(disc_sheet, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_width(disc_sheet, 1, 0);
    lv_obj_set_style_radius(disc_sheet, 12, 0);
    lv_obj_set_style_shadow_width(disc_sheet, 0, 0);
    lv_obj_set_style_pad_all(disc_sheet, 10, 0);
    lv_obj_set_style_pad_row(disc_sheet, 8, 0);
    lv_obj_clear_flag(disc_sheet, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(disc_sheet, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_flag(disc_sheet, LV_OBJ_FLAG_HIDDEN);

    /* Header: radar icon + status + rescan + close. */
    lv_obj_t *head = th_flat(disc_sheet);
    lv_obj_set_width(head, lv_pct(100));
    lv_obj_set_height(head, 46);
    lv_obj_set_style_pad_column(head, 10, 0);
    lv_obj_set_flex_align(head, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_clear_flag(head, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(head, LV_OBJ_FLAG_CLICKABLE);

    build_radar_icon(head);

    disc_status = th_label(head, "", th_font(15, TH_FONT_SEMIBOLD), TH_HEX_TEXT_2);
    lv_obj_set_flex_grow(disc_status, 1);
    lv_label_set_long_mode(disc_status, LV_LABEL_LONG_CLIP);

    /* Rescan: refresh glyph, or the donut while scanning. */
    lv_obj_t *rescan = lv_obj_create(head);
    th_apply_flat(rescan);
    lv_obj_set_size(rescan, 32, 32);
    lv_obj_set_style_radius(rescan, 6, 0);
    lv_obj_set_style_bg_color(rescan, th_color(TH_HEX_BORDER), LV_STATE_PRESSED);
    lv_obj_set_style_pad_all(rescan, 0, 0);
    lv_obj_clear_flag(rescan, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(rescan, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_event_cb(rescan, disc_rescan_clicked, LV_EVENT_CLICKED, NULL);
    if(lv_group_get_default()) lv_group_add_obj(lv_group_get_default(), rescan);

    disc_glyph = lv_obj_create(rescan);
    th_apply_flat(disc_glyph);
    lv_obj_set_size(disc_glyph, 16, 16);
    lv_obj_set_pos(disc_glyph, 8, 8);
    lv_obj_set_style_pad_all(disc_glyph, 0, 0);
    lv_obj_clear_flag(disc_glyph, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(disc_glyph, LV_OBJ_FLAG_CLICKABLE);
    {
        static const lv_point_precise_t arc[10] = {
            {12, 4}, {10, 3}, {8, 3}, {5, 3}, {3, 5},
            {3, 8}, {4, 11}, {7, 13}, {10, 13}, {12, 11},
        };
        static const lv_point_precise_t headp[3] = { {9, 3}, {13, 3}, {13, 7} };
        disc_line(disc_glyph, 0, 0, 16, 16, arc, 10, TH_HEX_FAINT);
        disc_line(disc_glyph, 0, 0, 16, 16, headp, 3, TH_HEX_FAINT);
    }

    /* Scanning donut as explicit polylines (faint full ring + green
     * comet), rotated by recomputing comet points in the tick —
     * lv_arc's default-theme fill proved unreliable here. */
    disc_donut = lv_obj_create(rescan);
    th_apply_flat(disc_donut);
    lv_obj_set_size(disc_donut, 32, 32);
    lv_obj_set_pos(disc_donut, 0, 0);
    lv_obj_set_style_pad_all(disc_donut, 0, 0);
    lv_obj_clear_flag(disc_donut, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_clear_flag(disc_donut, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(disc_donut, LV_OBJ_FLAG_HIDDEN);
    {
        static lv_point_precise_t track_p[17];
        static lv_point_precise_t comet_p[5];
        for(int k = 0; k <= 16; k++) {
            float a = (float)k * 22.5f * 0.0174533f;
            track_p[k].x = (lv_coord_t)(16 + 7 * cosf(a));
            track_p[k].y = (lv_coord_t)(16 + 7 * sinf(a));
        }
        disc_line(disc_donut, 0, 0, 32, 32, track_p, 17, TH_HEX_BORDER_STRONG);
        disc_comet_donut = lv_line_create(disc_donut);
        lv_line_set_points_mutable(disc_comet_donut, comet_p, 5);
        lv_obj_set_style_line_color(disc_comet_donut, th_color(TH_HEX_GREEN), LV_PART_MAIN);
        lv_obj_set_style_line_width(disc_comet_donut, 3, LV_PART_MAIN);
        lv_obj_clear_flag(disc_comet_donut, LV_OBJ_FLAG_CLICKABLE);
        lv_obj_clear_flag(disc_comet_donut, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_set_pos(disc_comet_donut, 0, 0);
        lv_obj_set_size(disc_comet_donut, 32, 32);
        disc_donut_p = comet_p;
        disc_update_donut();
    }

    /* Close: plain X in a 32px hit box. */
    lv_obj_t *closeb = lv_obj_create(head);
    th_apply_flat(closeb);
    lv_obj_set_size(closeb, 32, 32);
    lv_obj_set_style_radius(closeb, 6, 0);
    lv_obj_set_style_bg_color(closeb, th_color(TH_HEX_BORDER), LV_STATE_PRESSED);
    lv_obj_set_style_pad_all(closeb, 0, 0);
    lv_obj_clear_flag(closeb, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(closeb, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_event_cb(closeb, disc_close_clicked, LV_EVENT_CLICKED, NULL);
    if(lv_group_get_default()) lv_group_add_obj(lv_group_get_default(), closeb);
    {
        static const lv_point_precise_t xl1[2] = { {1, 1}, {11, 11} };
        static const lv_point_precise_t xl2[2] = { {11, 1}, {1, 11} };
        disc_line(closeb, 10, 10, 12, 12, xl1, 2, TH_HEX_FAINT);
        disc_line(closeb, 10, 10, 12, 12, xl2, 2, TH_HEX_FAINT);
    }

    lv_obj_t *sub = th_label(disc_sheet, "Tap a device to connect it",
                             th_font(15, TH_FONT_REGULAR), TH_HEX_FAINT);
    lv_obj_set_height(sub, 20);

    disc_hint = th_label(disc_sheet, "Press the refresh icon to search again",
                         th_font(15, TH_FONT_REGULAR), TH_HEX_FAINT);
    lv_obj_set_height(disc_hint, 20);
    lv_obj_add_flag(disc_hint, LV_OBJ_FLAG_HIDDEN);

    disc_rows = lv_obj_create(disc_sheet);
    th_apply_flat(disc_rows);
    lv_obj_set_flex_flow(disc_rows, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(disc_rows, lv_pct(100));
    lv_obj_set_height(disc_rows, LV_SIZE_CONTENT);
    lv_obj_set_style_pad_all(disc_rows, 0, 0);
    lv_obj_set_style_pad_row(disc_rows, 2, 0);
    lv_obj_clear_flag(disc_rows, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(disc_rows, LV_OBJ_FLAG_CLICKABLE);

    lv_timer_create(disc_tick_cb, 20, NULL);
    disc_refresh_header();
}

static void multi_toggle(void *user_data, const char *label, int checked)
{
    (void)user_data;
    char buf[160];
    snprintf(buf, sizeof(buf), "%s: %s (mock)", label, checked ? "on" : "off");
    ui_app_set_status(buf);
}

lv_obj_t *ui_devices_create(lv_obj_t *parent)
{
    lv_obj_t *page = lv_obj_create(parent);
    lv_obj_set_style_bg_opa(page, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(page, 0, 0);
    lv_obj_set_size(page, lv_pct(100), lv_pct(100));
    lv_obj_set_flex_flow(page, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_style_pad_all(page, 12, 0);
    lv_obj_set_style_pad_row(page, 14, 0);
    lv_obj_set_scrollbar_mode(page, LV_SCROLLBAR_MODE_AUTO);

    /* ---- Screen arrangement ----------------------------------------- */
    lv_obj_t *head = th_flat(page);
    lv_obj_set_width(head, lv_pct(100));
    lv_obj_set_height(head, 28);
    lv_obj_set_style_pad_column(head, 12, 0);
    th_label(head, "Screen arrangement", th_font(17, TH_FONT_BOLD), TH_HEX_TEXT);
    th_spacer(head);

    lv_obj_t *sub = th_label(page,
        "Lit edges show where the pointer crosses: green bars are this computer's exits, "
        "teal bars are entries on the linked computer. (Mock layout | drag a screen sideways to move it, double-click to swap.)",
        th_font(15, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    lv_obj_set_width(sub, lv_pct(100));
    /* Explicit two-line height: LVGL measures a wrapping label before
     * the flex parent settles its width, so auto-height stayed one line
     * and the paragraph clipped mid-sentence. */
    lv_obj_set_height(sub, 42);
    lv_label_set_long_mode(sub, LV_LABEL_LONG_WRAP);

    /* Arrangement mesh: THIS PC (left, exit right) <-> LINKED (right,
     * enter left), crossing arrows on the lit bars, chevrons at both
     * edges. Absolute layout inside a 166px panel; positions settle
     * from the panel's rendered width on SIZE_CHANGED. */
    mesh_panel = lv_obj_create(page);
    lv_obj_set_size(mesh_panel, lv_pct(100), MESH_H);
    lv_obj_set_style_bg_color(mesh_panel, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(mesh_panel, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(mesh_panel, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_width(mesh_panel, 1, 0);
    lv_obj_set_style_radius(mesh_panel, 12, 0);
    lv_obj_set_style_shadow_width(mesh_panel, 0, 0);
    lv_obj_set_style_pad_all(mesh_panel, 0, 0);
    lv_obj_clear_flag(mesh_panel, LV_OBJ_FLAG_SCROLLABLE);

    /* Vacated-slot ghost + magnetic landing target (shown mid-drag). */
    mesh_ghost = lv_obj_create(mesh_panel);
    th_apply_flat(mesh_ghost);
    lv_obj_set_style_border_color(mesh_ghost, th_color(TH_HEX_BORDER_STRONG), 0);
    lv_obj_set_style_border_width(mesh_ghost, 2, 0);
    lv_obj_set_style_radius(mesh_ghost, 10, 0);
    lv_obj_set_size(mesh_ghost, CARD_W, CARD_H);
    lv_obj_set_pos(mesh_ghost, MESH_MARG, CARD_Y);
    lv_obj_clear_flag(mesh_ghost, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(mesh_ghost, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_flag(mesh_ghost, LV_OBJ_FLAG_HIDDEN);

    mesh_target = lv_obj_create(mesh_panel);
    th_apply_flat(mesh_target);
    lv_obj_set_style_bg_color(mesh_target, th_color(TH_HEX_GREEN), 0);
    lv_obj_set_style_bg_opa(mesh_target, 16, 0);
    lv_obj_set_style_border_color(mesh_target, th_color(TH_HEX_GREEN), 0);
    lv_obj_set_style_border_width(mesh_target, 2, 0);
    lv_obj_set_style_radius(mesh_target, 10, 0);
    lv_obj_set_size(mesh_target, CARD_W, CARD_H);
    lv_obj_set_pos(mesh_target, MESH_MARG, CARD_Y);
    lv_obj_clear_flag(mesh_target, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(mesh_target, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_flag(mesh_target, LV_OBJ_FLAG_HIDDEN);

    ui_monitor_opts_t o_self = { 1, 0, 1, 1, 0, 0, 0, 0, 0 };
    mesh_local = ui_widgets_monitor_tile(mesh_panel, backend_stub_self_name(), &o_self);
    lv_obj_set_pos(mesh_local, MESH_MARG, CARD_Y);
    ui_monitor_opts_t o_peer = { 0, 0, 0, 0, 1, 0, 0, 0, 0 };
    mesh_peer = ui_widgets_monitor_tile(mesh_panel, "Studio-PC", &o_peer);
    lv_obj_set_pos(mesh_peer, MESH_MARG, CARD_Y);

    /* Crossing arrows: near (facing edges, green) + far (outer edges,
     * teal), heads on both ends (both-ways mock roles). Mutable point
     * storage is updated in place as the cards move. */
    {
        /* Points storage is the source of truth (updated in place by
         * redraw_arrows); mesh_layout resizes the line objects. */
        struct { lv_point_precise_t *pts; uint32_t cnt; uint32_t col; } defs[6] = {
            { near_line_p, 2, TH_HEX_GREEN },
            { near_ha_p,  3, TH_HEX_GREEN },
            { near_hb_p,  3, TH_HEX_GREEN },
            { far_line_p, 2, TH_HEX_TEAL },
            { far_ha_p,   3, TH_HEX_TEAL },
            { far_hb_p,   3, TH_HEX_TEAL },
        };
        for(int i = 0; i < 6; i++) {
            lv_obj_t *o = lv_line_create(mesh_panel);
            lv_line_set_points_mutable(o, defs[i].pts, defs[i].cnt);
            lv_obj_set_style_line_color(o, th_color(defs[i].col), LV_PART_MAIN);
            lv_obj_set_style_line_width(o, 2, LV_PART_MAIN);
            lv_obj_clear_flag(o, LV_OBJ_FLAG_CLICKABLE);
            lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
            lv_obj_set_pos(o, 0, 0);
            lv_obj_set_size(o, 960, MESH_H);
        }
    }

    /* Chevron buttons (38x38, glyph only, flash green on press). */
    {
        static const lv_point_precise_t gl[3] = { {11, 3}, {6, 9}, {11, 15} };
        static const lv_point_precise_t gr[3] = { {7, 3}, {12, 9}, {7, 15} };
        const lv_point_precise_t *gs[2] = { gl, gr };
        lv_obj_t **btns[2] = { &chev_l_btn, &chev_r_btn };
        lv_obj_t **glyphs[2] = { &chev_l_glyph, &chev_r_glyph };
        for(int s = 0; s < 2; s++) {
            lv_obj_t *b = lv_obj_create(mesh_panel);
            th_apply_flat(b);
            lv_obj_set_size(b, 38, 38);
            lv_obj_set_pos(b, s ? 880 : 0, 72);
            lv_obj_set_style_radius(b, 9, 0);
            lv_obj_set_style_border_color(b, th_color(TH_HEX_ACCENT), LV_STATE_FOCUSED);
            lv_obj_set_style_border_width(b, 1, LV_STATE_FOCUSED);
            lv_obj_clear_flag(b, LV_OBJ_FLAG_SCROLLABLE);
            lv_obj_add_flag(b, LV_OBJ_FLAG_CLICKABLE);
            lv_obj_add_event_cb(b, chev_clicked, LV_EVENT_CLICKED, (void *)(intptr_t)s);
            if(lv_group_get_default()) lv_group_add_obj(lv_group_get_default(), b);
            *btns[s] = b;
            lv_obj_t *g = lv_line_create(b);
            lv_line_set_points(g, gs[s], 3);
            lv_obj_set_style_line_color(g, th_color(TH_HEX_FAINT), LV_PART_MAIN);
            lv_obj_set_style_line_width(g, 2, LV_PART_MAIN);
            lv_obj_clear_flag(g, LV_OBJ_FLAG_CLICKABLE);
            lv_obj_clear_flag(g, LV_OBJ_FLAG_SCROLLABLE);
            lv_obj_set_pos(g, 10, 10);
            lv_obj_set_size(g, 18, 18);
            *glyphs[s] = g;
        }
    }

    /* Drag handlers on both monitors. */
    lv_obj_t *tiles[2] = { mesh_local, mesh_peer };
    for(int i = 0; i < 2; i++) {
        lv_obj_add_event_cb(tiles[i], mesh_tile_events, LV_EVENT_CLICKED, (void *)(intptr_t)i);
        lv_obj_add_event_cb(tiles[i], mesh_tile_events, LV_EVENT_PRESSED, (void *)(intptr_t)i);
        lv_obj_add_event_cb(tiles[i], mesh_tile_events, LV_EVENT_PRESSING, (void *)(intptr_t)i);
        lv_obj_add_event_cb(tiles[i], mesh_tile_events, LV_EVENT_RELEASED, (void *)(intptr_t)i);
        lv_obj_add_event_cb(tiles[i], mesh_tile_events, LV_EVENT_DOUBLE_CLICKED, (void *)(intptr_t)i);
    }

    lv_obj_add_event_cb(mesh_panel, mesh_size_cb, LV_EVENT_SIZE_CHANGED, NULL);
    lv_obj_update_layout(mesh_panel);
    mesh_layout();

    /* ---- Crossing edges ---------------------------------------------- */
    th_hairline(page);
    lv_obj_t *chead = th_flat(page);
    lv_obj_set_width(chead, lv_pct(100));
    lv_obj_set_height(chead, 28);
    lv_obj_set_style_pad_column(chead, 12, 0);
    th_label(chead, "Crossing edges", th_font(17, TH_FONT_BOLD), TH_HEX_TEXT);
    th_spacer(chead);

    /* Both-edges (wraparound) is the only switching discipline; the
     * Guide page explains how switching works. */
    lv_obj_t *enote = th_label(page,
        "Both horizontal edges cross | push past either edge and control wraps to the other screen. Push back the same way to return.",
        th_font(15, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    lv_obj_set_width(enote, lv_pct(100));
    lv_label_set_long_mode(enote, LV_LABEL_LONG_WRAP);

    /* ---- Multi-node grid ---------------------------------------------- */
    th_hairline(page);
    lv_obj_t *mcard = th_card(page);
    lv_obj_set_width(mcard, lv_pct(100));
    lv_obj_set_height(mcard, 326);
    ui_widgets_toggle_row(mcard, "Multi-node grid (up to 15 computers, 5 x 3)", 0, multi_toggle, NULL);
    ui_widgets_toggle_row(mcard, "Horizontal edges (left / right)", 1, multi_toggle, NULL);
    ui_widgets_toggle_row(mcard, "Vertical edges (top / bottom)", 1, multi_toggle, NULL);
    ui_widgets_toggle_row(mcard, "Wrap around outer edges", 1, multi_toggle, NULL);
    lv_obj_t *mnote = th_label(mcard,
        "Wrap on: push off a bare outer edge and the pointer re-enters the opposite edge of that "
        "row/column. Wrap off: outer edges clamp, like a real desk edge. (Mock toggles)",
        th_font(14, TH_FONT_REGULAR), TH_HEX_FAINT);
    lv_obj_set_width(mnote, lv_pct(100));
    /* Explicit two-line height so the wrapping note is never cut off. */
    lv_obj_set_height(mnote, 38);
    lv_label_set_long_mode(mnote, LV_LABEL_LONG_WRAP);

    /* ---- Allowed devices (SET-06 rows with overflow menus) ---------- */
    lv_obj_t *ahead = th_flat(page);
    lv_obj_set_width(ahead, lv_pct(100));
    lv_obj_set_height(ahead, 36);
    lv_obj_set_style_pad_column(ahead, 8, 0);
    lv_obj_set_flex_align(ahead, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    th_label(ahead, "Allowed devices", th_font(18, TH_FONT_BOLD), TH_HEX_TEXT_2);
    th_spacer(ahead);
    lv_obj_t *scan_btn = th_button(ahead, "Scan", TH_BTN_SECONDARY, 86, 36);
    lv_obj_add_event_cb(scan_btn, disc_scan_btn_clicked, LV_EVENT_CLICKED, NULL);
    lv_obj_t *plus_btn = lv_obj_create(ahead);
    th_apply_flat(plus_btn);
    lv_obj_set_size(plus_btn, 32, 32);
    lv_obj_set_style_radius(plus_btn, 6, 0);
    lv_obj_set_style_bg_color(plus_btn, th_color(TH_HEX_BORDER), LV_STATE_PRESSED);
    lv_obj_set_style_pad_all(plus_btn, 0, 0);
    lv_obj_clear_flag(plus_btn, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(plus_btn, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_event_cb(plus_btn, disc_plus_clicked, LV_EVENT_CLICKED, NULL);
    if(lv_group_get_default()) lv_group_add_obj(lv_group_get_default(), plus_btn);
    lv_obj_t *plus_lbl = th_label(plus_btn, "+", th_font(20, TH_FONT_SEMIBOLD), TH_HEX_TEXT_2);
    lv_obj_align(plus_lbl, LV_ALIGN_CENTER, 0, -1);

    allowed_page = page;
    int n = 0;
    const backend_peer_t *nearby = backend_stub_nearby(&n);
    allowed_count = n < 8 ? n : 8;
    for(int i = 0; i < allowed_count; i++)
        build_allowed_row(page, i, &nearby[i]);
    if(n == 0) {
        th_label(page, "No computers yet. Press + to add one, or Scan to find some.",
                 th_font(14, TH_FONT_REGULAR), TH_HEX_FAINT);
    }
    build_rename_editor(page);
    build_discovery_sheet(page);

    return page;
}
