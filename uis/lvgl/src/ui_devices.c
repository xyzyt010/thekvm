#include "ui_devices.h"
#include "ui_app.h"
#include "ui_widgets.h"
#include "theme_c.h"
#include "backend_stub.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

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
    lv_obj_set_height(mcard, 298);
    ui_widgets_toggle_row(mcard, "Multi-node grid (up to 15 computers, 5 x 3)", 0, multi_toggle, NULL);
    ui_widgets_toggle_row(mcard, "Horizontal edges (left / right)", 1, multi_toggle, NULL);
    ui_widgets_toggle_row(mcard, "Vertical edges (top / bottom)", 1, multi_toggle, NULL);
    ui_widgets_toggle_row(mcard, "Wrap around outer edges", 1, multi_toggle, NULL);
    lv_obj_t *mnote = th_label(mcard,
        "Wrap on: push off a bare outer edge and the pointer re-enters the opposite edge of that "
        "row/column. Wrap off: outer edges clamp, like a real desk edge. (Mock toggles)",
        th_font(14, TH_FONT_REGULAR), TH_HEX_FAINT);
    lv_obj_set_width(mnote, lv_pct(100));
    lv_label_set_long_mode(mnote, LV_LABEL_LONG_WRAP);

    /* ---- Allowed devices (read-only mirror of the book) -------------- */
    lv_obj_t *ahead = th_flat(page);
    lv_obj_set_width(ahead, lv_pct(100));
    lv_obj_set_height(ahead, 26);
    th_label(ahead, "Allowed devices", th_font(18, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    th_spacer(ahead);

    int n = 0;
    const backend_peer_t *nearby = backend_stub_nearby(&n);
    for(int i = 0; i < n; i++) {
        ui_widgets_peer_row(page, i + 1, nearby[i].name, nearby[i].address,
                            nearby[i].connected && nearby[i].driving);
    }

    return page;
}
