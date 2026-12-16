#include "ui_widgets.h"
#include "theme_c.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static lv_obj_t *rect(lv_obj_t *parent, int32_t x, int32_t y, int32_t w, int32_t h,
                 uint32_t color_hex, int32_t radius)
{
    /* Absolutely-positioned flat rect used inside monitor tiles. Modeled
     * like the Slint app's monitor glyphs: bezel/screen/neck/base/edge
     * bars are plain rounded rectangles, no images, no font glyphs. */
    lv_obj_t *o = lv_obj_create(parent);
    th_apply_flat(o);
    lv_obj_set_style_bg_color(o, th_color(color_hex), 0);
    lv_obj_set_style_bg_opa(o, LV_OPA_COVER, 0);
    lv_obj_set_style_radius(o, radius, 0);
    lv_obj_set_size(o, w, h);
    lv_obj_set_pos(o, x, y);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    return o;
}

/* Tile edge chevrons as line Vs at the Slint MonitorCard coordinates
 * (10x10 boxes beside the lit bars). Points live in a small static
 * pool; tiles are few and glyphs are created once. */
static lv_point_precise_t chev_pool[128][3];
static int chev_pool_n;
static lv_obj_t *tile_chev(lv_obj_t *parent, int32_t x, int32_t y, int32_t w, int32_t h,
                           const lv_point_precise_t pts[3], uint32_t color_hex)
{
    lv_point_precise_t *slot = chev_pool[chev_pool_n++];
    for(int i = 0; i < 3; i++) slot[i] = pts[i];
    lv_obj_t *o = lv_line_create(parent);
    lv_line_set_points(o, slot, 3);
    lv_obj_set_style_line_color(o, th_color(color_hex), LV_PART_MAIN);
    lv_obj_set_style_line_width(o, 2, LV_PART_MAIN);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_pos(o, x, y);
    lv_obj_set_size(o, w, h);
    return o;
}

/* Per-tile edge bar/chevron refs (LVGL 9.3 has no object-name API);
 * stashed in the tile's user_data for set_edges. */
typedef struct {
    lv_obj_t *bar_xl, *bar_xr, *bar_el, *bar_er;
    lv_obj_t *chev_xl, *chev_xr, *chev_el, *chev_er;
} tile_edges_t;

/* Status dot, no green: bullseye = grey outline ring + inner white
 * dot with a clear gap (active); hollow ring alone (idle). The ring
 * is the dot object itself; child 0 is the inner dot. */
void ui_widgets_dot_set(lv_obj_t *o, int active)
{
    if(!o) return;
    lv_obj_set_style_bg_opa(o, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_color(o, th_color(TH_HEX_DOT_IDLE), 0);
    lv_obj_set_style_border_width(o, 2, 0);
    lv_obj_t *inner = lv_obj_get_child(o, 0);
    if(inner) {
        if(active) lv_obj_clear_flag(inner, LV_OBJ_FLAG_HIDDEN);
        else       lv_obj_add_flag(inner, LV_OBJ_FLAG_HIDDEN);
    }
}

lv_obj_t *ui_widgets_dot_state(lv_obj_t *parent, int active, int32_t size)
{
    lv_obj_t *o = lv_obj_create(parent);
    th_apply_flat(o);
    lv_obj_set_style_radius(o, size / 2, 0);
    lv_obj_set_size(o, size, size);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    /* Inner bullseye dot: centred, ~42% of the ring, white. */
    lv_obj_t *inner = lv_obj_create(o);
    th_apply_flat(inner);
    int32_t isz = size * 42 / 100;
    if(isz < 2) isz = 2;
    lv_obj_set_style_bg_color(inner, th_color(0xFFFFFF), 0);
    lv_obj_set_style_bg_opa(inner, LV_OPA_COVER, 0);
    lv_obj_set_style_radius(inner, isz / 2, 0);
    lv_obj_set_size(inner, isz, isz);
    lv_obj_align(inner, LV_ALIGN_CENTER, 0, 0);
    lv_obj_clear_flag(inner, LV_OBJ_FLAG_SCROLLABLE);
    ui_widgets_dot_set(o, active);
    return o;
}

lv_obj_t *ui_widgets_dot(lv_obj_t *parent, uint32_t color_hex, int32_t size)
{
    lv_obj_t *o = lv_obj_create(parent);
    th_apply_flat(o);
    lv_obj_set_style_bg_color(o, th_color(color_hex), 0);
    lv_obj_set_style_bg_opa(o, LV_OPA_COVER, 0);
    lv_obj_set_style_radius(o, size / 2, 0);
    lv_obj_set_size(o, size, size);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    return o;
}

/* --- toggle row -------------------------------------------------------- */

typedef struct {
    const char *label;
    ui_toggle_cb_t cb;
    void *user_data;
} toggle_ctx_t;

static void toggle_event(lv_event_t *e)
{
    lv_obj_t *sw = lv_event_get_target(e);
    toggle_ctx_t *ctx = (toggle_ctx_t *)lv_event_get_user_data(e);
    int checked = lv_obj_has_state(sw, LV_STATE_CHECKED) ? 1 : 0;
    if(ctx && ctx->cb) ctx->cb(ctx->user_data, ctx->label, checked);
}

lv_obj_t *ui_widgets_toggle_row(lv_obj_t *parent, const char *label, int checked,
                                ui_toggle_cb_t cb, void *user_data)
{
    lv_obj_t *row = lv_obj_create(parent);
    th_apply_flat(row);
    lv_obj_set_flex_flow(row, LV_FLEX_FLOW_ROW);
    lv_obj_set_width(row, lv_pct(100));
    lv_obj_set_height(row, 36);
    lv_obj_clear_flag(row, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_flex_align(row, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    lv_obj_t *lbl = th_label(row, label, th_font(17, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    lv_obj_set_flex_grow(lbl, 1);

    lv_obj_t *sw = lv_switch_create(row);
    th_apply_switch(sw);
    if(checked) lv_obj_add_state(sw, LV_STATE_CHECKED);

    toggle_ctx_t *ctx = (toggle_ctx_t *)malloc(sizeof(toggle_ctx_t));
    if(ctx) {
        ctx->label = label;
        ctx->cb = cb;
        ctx->user_data = user_data;
    }
    lv_obj_add_event_cb(sw, toggle_event, LV_EVENT_VALUE_CHANGED, ctx);
    return row;
}

/* --- monitor tile ------------------------------------------------------ */

lv_obj_t *ui_widgets_monitor_tile(lv_obj_t *parent, const char *name,
                                  const ui_monitor_opts_t *opts)
{
    /* Slint MonitorCard anatomy (160x118): body 160x98 radius 9 bg
     * #17171a for local and peer alike; screen 146x80 at (7,7) radius 4
     * (local gradient approximated by its deep-green stop #0e2a1c,
     * peer #141414); 3px edge bars with chevrons; 11/800 title +
     * 15/700 name left-aligned on the screen; bottom-centre LED;
     * neck 16x9 at (72,100), base 48x4 at (56,109). Dimmed = whole
     * card at 55% opacity. */
    lv_obj_t *tile = lv_obj_create(parent);
    th_apply_flat(tile);
    lv_obj_set_size(tile, 160, 118);
    lv_obj_clear_flag(tile, LV_OBJ_FLAG_SCROLLABLE);
    if(opts->dimmed) lv_obj_set_style_opa(tile, 140, 0);

    uint32_t screen = opts->dimmed ? 0x0A0A0A : (opts->is_self ? 0x0E2A1C : 0x141414);
    uint32_t stand  = 0x26262A;
    uint32_t title_col = opts->dimmed ? TH_HEX_FAINT
                                      : (opts->is_self ? 0x6EE7B7 : 0x78716C);

    /* Bezel/body */
    lv_obj_t *bz = lv_obj_create(tile);
    th_apply_flat(bz);
    lv_obj_set_style_bg_color(bz, th_color(0x17171A), 0);
    lv_obj_set_style_bg_opa(bz, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(bz, th_color(TH_HEX_BORDER_STRONG), 0);
    lv_obj_set_style_border_width(bz, 2, 0);
    lv_obj_set_style_radius(bz, 9, 0);
    lv_obj_set_size(bz, 160, 98);
    lv_obj_set_pos(bz, 0, 0);
    lv_obj_clear_flag(bz, LV_OBJ_FLAG_SCROLLABLE);

    /* Screen (inside bezel) */
    lv_obj_t *sc = lv_obj_create(bz);
    th_apply_flat(sc);
    lv_obj_set_style_bg_color(sc, th_color(screen), 0);
    lv_obj_set_style_bg_opa(sc, LV_OPA_COVER, 0);
    lv_obj_set_style_radius(sc, 4, 0);
    lv_obj_set_size(sc, 146, 80);
    lv_obj_set_pos(sc, 7, 7);
    lv_obj_clear_flag(sc, LV_OBJ_FLAG_SCROLLABLE);

    /* Lit edge bars (3px): green exits, teal entries, with chevrons.
     * All four horizontal bars + chevrons always exist (tracked in
     * user_data) so the arrangement mesh can flip a tile's lit side
     * via set_edges. */
    {
        static const lv_point_precise_t c_xl[3] = { {8, 2}, {3, 5}, {8, 8} };
        static const lv_point_precise_t c_el[3] = { {3, 2}, {8, 5}, {3, 8} };
        static const lv_point_precise_t c_xr[3] = { {2, 2}, {7, 5}, {2, 8} };
        static const lv_point_precise_t c_er[3] = { {8, 2}, {3, 5}, {8, 8} };
        tile_edges_t *te = (tile_edges_t *)malloc(sizeof(tile_edges_t));
        te->bar_xl = rect(sc, 0, 14, 3, 52, TH_HEX_GREEN, 1);
        te->chev_xl = tile_chev(sc, 7, 35, 10, 10, c_xl, TH_HEX_GREEN);
        te->bar_xr = rect(sc, 143, 14, 3, 52, TH_HEX_GREEN, 1);
        te->chev_xr = tile_chev(sc, 129, 35, 10, 10, c_xr, TH_HEX_GREEN);
        te->bar_el = rect(sc, 0, 14, 3, 52, TH_HEX_TEAL, 1);
        te->chev_el = tile_chev(sc, 7, 35, 10, 10, c_el, TH_HEX_TEAL);
        te->bar_er = rect(sc, 143, 14, 3, 52, TH_HEX_TEAL, 1);
        te->chev_er = tile_chev(sc, 129, 35, 10, 10, c_er, TH_HEX_TEAL);
        lv_obj_set_user_data(tile, te);
        ui_widgets_monitor_tile_set_edges(tile, opts->exit_left, opts->exit_right,
                                          opts->enter_left, opts->enter_right);
    }
    /* Vertical bars + chevrons (16x10 Vs, Slint coordinates). */
    {
        static const lv_point_precise_t v_up[3]   = { {3, 8}, {8, 3}, {13, 8} };
        static const lv_point_precise_t v_down[3] = { {3, 2}, {8, 7}, {13, 2} };
        if(opts->exit_top) {
            rect(sc, 47, 0, 52, 3, TH_HEX_GREEN, 1);
            tile_chev(sc, 65, 5, 16, 10, v_up, TH_HEX_GREEN);
        }
        if(opts->enter_top) {
            rect(sc, 47, 0, 52, 3, TH_HEX_TEAL, 1);
            tile_chev(sc, 65, 5, 16, 10, v_down, TH_HEX_TEAL);
        }
        if(opts->enter_bottom) {
            rect(sc, 47, 77, 52, 3, TH_HEX_TEAL, 1);
            tile_chev(sc, 65, 65, 16, 10, v_up, TH_HEX_TEAL);
        }
        if(opts->exit_bottom) {
            rect(sc, 47, 77, 52, 3, TH_HEX_GREEN, 1);
            tile_chev(sc, 65, 65, 16, 10, v_down, TH_HEX_GREEN);
        }
    }

    /* Title (11/800, letter-spaced) + name (15/700), left-aligned. */
    lv_obj_t *tt = th_label(sc, opts->title ? opts->title
                                            : (opts->is_self ? "THIS PC" : "LINKED"),
                            th_font(11, TH_FONT_XBOLD), title_col);
    lv_obj_set_style_text_letter_space(tt, 1, 0);
    lv_obj_set_pos(tt, 8, 5);
    lv_obj_t *nm = th_label(sc, name, th_font(15, TH_FONT_BOLD),
                            opts->dimmed ? TH_HEX_FAINT : TH_HEX_TEXT);
    lv_obj_set_width(nm, 128);
    lv_label_set_long_mode(nm, LV_LABEL_LONG_CLIP);
    lv_obj_set_pos(nm, 8, 19);

    /* Power LED: bottom-centre of the bezel, bullseye when holding
     * the cursor, hollow ring otherwise. */
    lv_obj_t *led = ui_widgets_dot_state(bz, opts->led_green, 6);
    lv_obj_set_pos(led, 77, 90);

    /* Neck + base. */
    rect(tile, 72, 100, 16, 9, stand, 1);
    rect(tile, 56, 109, 48, 4, stand, 1);
    return tile;
}

void ui_widgets_monitor_tile_set_edges(lv_obj_t *tile, int exit_left,
                                       int exit_right, int enter_left,
                                       int enter_right)
{
    if(!tile) return;
    tile_edges_t *te = (tile_edges_t *)lv_obj_get_user_data(tile);
    if(!te) return;
    const struct { lv_obj_t *bar; lv_obj_t *chev; int on; } m[4] = {
        { te->bar_xl, te->chev_xl, exit_left },
        { te->bar_xr, te->chev_xr, exit_right },
        { te->bar_el, te->chev_el, enter_left },
        { te->bar_er, te->chev_er, enter_right },
    };
    for(int i = 0; i < 4; i++) {
        lv_obj_t *objs[2] = { m[i].bar, m[i].chev };
        for(int k = 0; k < 2; k++) {
            if(!objs[k]) continue;
            if(m[i].on) lv_obj_clear_flag(objs[k], LV_OBJ_FLAG_HIDDEN);
            else        lv_obj_add_flag(objs[k], LV_OBJ_FLAG_HIDDEN);
        }
    }
}

/* --- peer row ---------------------------------------------------------- */

lv_obj_t *ui_widgets_peer_row(lv_obj_t *parent, int number, const char *name,
                              const char *address, int driving)
{
    lv_obj_t *row = lv_obj_create(parent);
    th_apply_flat(row);
    lv_obj_set_flex_flow(row, LV_FLEX_FLOW_ROW);
    lv_obj_set_width(row, lv_pct(100));
    lv_obj_set_height(row, 40);
    lv_obj_set_style_pad_column(row, 6, 0);
    lv_obj_set_flex_align(row, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_clear_flag(row, LV_OBJ_FLAG_SCROLLABLE);

    ui_widgets_dot_state(row, driving, 10);

    char num[16];
    snprintf(num, sizeof(num), "%d.", number);
    lv_obj_t *n = th_label(row, num, th_font(18, TH_FONT_BOLD), TH_HEX_MUTED);
    lv_obj_set_width(n, 28);

    th_label(row, name, th_font(16, TH_FONT_REGULAR), TH_HEX_TEXT);
    /* Centre dash between name and IP (Slint Devices parity). */
    lv_obj_t *dash = th_label(row, "\xE2\x80\x93", th_font(16, TH_FONT_SEMIBOLD), TH_HEX_MUTED);
    lv_obj_set_style_pad_left(dash, 2, 0);
    lv_obj_set_style_pad_right(dash, 2, 0);
    /* Address left-packed right after the dash (Slint parity), not
     * pinned to the far edge. */
    lv_obj_t *ad = th_label(row, address, th_font(16, TH_FONT_REGULAR), TH_HEX_FAINT);
    lv_obj_set_style_pad_left(ad, 6, 0);
    return row;
}
