#include "ui_widgets.h"
#include "theme_c.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void rect(lv_obj_t *parent, int32_t x, int32_t y, int32_t w, int32_t h,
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
    lv_obj_set_height(row, 44);
    lv_obj_set_style_pad_column(row, 12, 0);
    lv_obj_clear_flag(row, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_style_align(row, LV_ALIGN_CENTER, 0);

    lv_obj_t *lbl = th_label(row, label, &lv_font_montserrat_16, TH_HEX_TEXT_2);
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
    /* Tile is 190x134: bezel+screen on top, neck+base below (like the
     * Slint MonitorCard: bezel, screen, neck, base). */
    lv_obj_t *tile = lv_obj_create(parent);
    th_apply_flat(tile);
    lv_obj_set_size(tile, 190, 134);
    lv_obj_clear_flag(tile, LV_OBJ_FLAG_SCROLLABLE);

    uint32_t bezel = opts->is_self ? TH_HEX_NAVY : 0x17171A;
    uint32_t screen = opts->dimmed ? 0x0A0A0A : (opts->is_self ? 0x0E2A1C : 0x101318);
    uint32_t stand  = opts->dimmed ? 0x1C1C1F : 0x26262A;

    /* Bezel */
    lv_obj_t *bz = lv_obj_create(tile);
    th_apply_flat(bz);
    lv_obj_set_style_bg_color(bz, th_color(bezel), 0);
    lv_obj_set_style_bg_opa(bz, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(bz, th_color(TH_HEX_BORDER_STRONG), 0);
    lv_obj_set_style_border_width(bz, 1, 0);
    lv_obj_set_style_radius(bz, 9, 0);
    lv_obj_set_size(bz, 172, 100);
    lv_obj_set_pos(bz, 9, 2);
    lv_obj_clear_flag(bz, LV_OBJ_FLAG_SCROLLABLE);

    /* Screen (inside bezel) */
    lv_obj_t *sc = lv_obj_create(bz);
    th_apply_flat(sc);
    lv_obj_set_style_bg_color(sc, th_color(screen), 0);
    lv_obj_set_style_bg_opa(sc, LV_OPA_COVER, 0);
    lv_obj_set_style_radius(sc, 4, 0);
    lv_obj_set_size(sc, 156, 82);
    lv_obj_set_pos(sc, 8, 8);
    lv_obj_clear_flag(sc, LV_OBJ_FLAG_SCROLLABLE);

    /* Lit edge bars on the screen, Slint-style: green exits, teal entries. */
    if(opts->exit_right)   rect(sc, 152, 15, 4, 52, TH_HEX_GREEN, 2);
    if(opts->enter_left)   rect(sc, 0,   15, 4, 52, TH_HEX_TEAL, 2);
    if(opts->exit_top)     rect(sc, 52,  0,  52, 4, TH_HEX_GREEN, 2);
    if(opts->enter_bottom) rect(sc, 52,  78, 52, 4, TH_HEX_TEAL, 2);

    /* Computer name centred on the screen (+ "this computer" caption). */
    lv_obj_t *nm = th_label(sc, name, &lv_font_montserrat_16,
                            opts->dimmed ? TH_HEX_FAINT : TH_HEX_TEXT);
    lv_obj_set_width(nm, 150);
    lv_obj_set_style_text_align(nm, LV_TEXT_ALIGN_CENTER, 0);
    lv_obj_align(nm, LV_ALIGN_CENTER, 0, opts->is_self ? -8 : 0);
    if(opts->is_self) {
        lv_obj_t *cap = th_label(sc, "THIS PC", &lv_font_montserrat_14, TH_HEX_BLUE);
        lv_obj_align(cap, LV_ALIGN_CENTER, 0, 14);
    }

    /* Power LED, top-right of the bezel. */
    lv_obj_t *led = ui_widgets_dot(bz, opts->led_green ? TH_HEX_GREEN : TH_HEX_DOT_IDLE, 8);
    lv_obj_set_pos(led, 158, 6);

    /* Neck + base. */
    rect(tile, 87, 104, 16, 10, stand, 2);
    rect(tile, 62, 116, 66, 5, stand, 2);

    /* Brand-blue corner chip on this computer's bezel (canonical mark
     * colours navy #1d2b3a + blue #4a6cff, also used in the tab bar). */
    if(opts->is_self) {
        rect(bz, 8, 6, 12, 8, TH_HEX_BLUE, 2);
    }
    return tile;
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
    lv_obj_set_style_align(row, LV_ALIGN_CENTER, 0);
    lv_obj_clear_flag(row, LV_OBJ_FLAG_SCROLLABLE);

    ui_widgets_dot(row, driving ? TH_HEX_GREEN : TH_HEX_DOT_IDLE, 11);

    char num[16];
    snprintf(num, sizeof(num), "%d.", number);
    lv_obj_t *n = th_label(row, num, &lv_font_montserrat_18, TH_HEX_MUTED);
    lv_obj_set_width(n, 30);

    th_label(row, name, &lv_font_montserrat_16, TH_HEX_TEXT);
    lv_obj_t *ad = th_label(row, address, &lv_font_montserrat_16, TH_HEX_FAINT);
    lv_obj_set_flex_grow(ad, 1);
    lv_obj_set_style_text_align(ad, LV_TEXT_ALIGN_RIGHT, 0);
    return row;
}
