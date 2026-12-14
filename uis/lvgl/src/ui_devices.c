#include "ui_devices.h"
#include "ui_app.h"
#include "ui_widgets.h"
#include "theme_c.h"
#include "backend_stub.h"
#include <stdio.h>
#include <string.h>

/* Devices page: spatial arrangement grid + crossing edges + multi-node.
 * backend_stub seam: tiles/rows/toggles are mock; the real app feeds
 * live link state (powered/LED/driving) and grid placement from the
 * daemon. Clicking a tile or picker only previews the selection. */

static lv_obj_t *edge_value_lbl;
static lv_obj_t *edge_single_card;
static lv_obj_t *edge_mirror_card;
static int edge_mode; /* 0 single, 1 mirror */

static void tile_clicked(lv_event_t *e)
{
    lv_obj_t *tile = (lv_obj_t *)lv_event_get_target(e);
    const char *name = (const char *)lv_event_get_user_data(e);
    /* Highlight the clicked tile with the green accent border. */
    lv_obj_t *bezel = lv_obj_get_child(tile, 0);
    if(bezel) lv_obj_set_style_border_color(bezel, th_color(TH_HEX_GREEN), 0);
    char buf[128];
    snprintf(buf, sizeof(buf), "Selected %s (mock layout; drag wiring comes with the daemon)", name);
    ui_app_set_status(buf);
}

static void tile_add(lv_obj_t *parent, const char *name, const ui_monitor_opts_t *opts)
{
    lv_obj_t *tile = ui_widgets_monitor_tile(parent, name, opts);
    lv_obj_add_event_cb(tile, tile_clicked, LV_EVENT_CLICKED, (void *)name);
}

static void edge_pick(lv_event_t *e)
{
    edge_mode = (int)(intptr_t)lv_event_get_user_data(e);
    lv_label_set_text(edge_value_lbl, edge_mode ? "Mirror" : "Single");
    lv_obj_set_style_border_color(edge_single_card,
        th_color(edge_mode == 0 ? TH_HEX_GREEN : TH_HEX_BORDER), 0);
    lv_obj_set_style_border_color(edge_mirror_card,
        th_color(edge_mode == 1 ? TH_HEX_GREEN : TH_HEX_BORDER), 0);
    ui_app_set_status(edge_mode ? "Crossing edges: Mirror (mock)"
                                : "Crossing edges: Single (mock)");
}

static void multi_toggle(void *user_data, const char *label, int checked)
{
    (void)user_data;
    char buf[160];
    snprintf(buf, sizeof(buf), "%s: %s (mock)", label, checked ? "on" : "off");
    ui_app_set_status(buf);
}

static void edge_card(lv_obj_t *parent, const char *title, const char *sub,
                      int mode, lv_obj_t **out)
{
    lv_obj_t *card = th_card(parent);
    lv_obj_set_size(card, 252, 78);
    lv_obj_set_style_pad_all(card, 14, 0);
    lv_obj_set_style_pad_row(card, 6, 0);
    lv_obj_set_style_border_color(card, th_color(mode == edge_mode ? TH_HEX_GREEN : TH_HEX_BORDER), 0);
    th_label(card, title, &lv_font_montserrat_18, TH_HEX_TEXT);
    lv_obj_t *s = th_label(card, sub, &lv_font_montserrat_14, TH_HEX_FAINT);
    lv_obj_set_width(s, 224);
    lv_label_set_long_mode(s, LV_LABEL_LONG_WRAP);
    lv_obj_add_event_cb(card, edge_pick, LV_EVENT_CLICKED, (void *)(intptr_t)mode);
    *out = card;
}

lv_obj_t *ui_devices_create(lv_obj_t *parent)
{
    edge_mode = 1; /* Mirror, as in the Slint default */

    lv_obj_t *page = lv_obj_create(parent);
    lv_obj_set_style_bg_opa(page, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(page, 0, 0);
    lv_obj_set_size(page, lv_pct(100), lv_pct(100));
    lv_obj_set_flex_flow(page, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_style_pad_all(page, 20, 0);
    lv_obj_set_style_pad_row(page, 14, 0);
    lv_obj_set_scrollbar_mode(page, LV_SCROLLBAR_MODE_AUTO);

    /* ---- Screen arrangement ----------------------------------------- */
    lv_obj_t *head = th_flat(page);
    lv_obj_set_width(head, lv_pct(100));
    lv_obj_set_height(head, 28);
    lv_obj_set_style_pad_column(head, 12, 0);
    th_label(head, "Screen arrangement", &lv_font_montserrat_20, TH_HEX_TEXT);
    th_label(head, "Mirror", &lv_font_montserrat_16, TH_HEX_GREEN);
    th_spacer(head);

    lv_obj_t *sub = th_label(page,
        "Lit edges show where the pointer crosses: green bars are this computer's exits, "
        "teal bars are entries on the linked computer. (Mock layout | click a screen to select it.)",
        &lv_font_montserrat_14, TH_HEX_FAINT);
    lv_obj_set_width(sub, lv_pct(100));
    lv_label_set_long_mode(sub, LV_LABEL_LONG_WRAP);

    /* Spatial grid: 2 rows. Top row: dimmed neighbour + empty cell.
     * Bottom row: THIS PC (left) facing Studio-PC (right). */
    lv_obj_t *grid = lv_obj_create(page);
    th_apply_card(grid);
    lv_obj_set_flex_flow(grid, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(grid, lv_pct(100));
    lv_obj_set_height(grid, 310);
    lv_obj_set_style_pad_all(grid, 18, 0);
    lv_obj_set_style_pad_row(grid, 14, 0);
    lv_obj_set_style_align(grid, LV_ALIGN_CENTER, 0);
    lv_obj_set_style_pad_column(grid, 26, 0);
    lv_obj_clear_flag(grid, LV_OBJ_FLAG_SCROLLABLE);

    /* Row 1: Living-room-PC above, empty cell right */
    lv_obj_t *r1 = th_flat(grid);
    lv_obj_set_width(r1, lv_pct(100));
    lv_obj_set_style_align(r1, LV_ALIGN_CENTER, 0);
    lv_obj_set_flex_align(r1, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    ui_monitor_opts_t o_living = { 0, 1, 0, 0, 0, 0, 0 };
    tile_add(r1, "Living-room-PC", &o_living);
    lv_obj_t *empty = lv_obj_create(r1);
    th_apply_flat(empty);
    lv_obj_set_style_border_color(empty, th_color(TH_HEX_BORDER_STRONG), 0);
    lv_obj_set_style_border_width(empty, 1, 0);
    lv_obj_set_style_radius(empty, 9, 0);
    lv_obj_set_size(empty, 190, 126);
    lv_obj_t *el = th_label(empty, "empty", &lv_font_montserrat_14, TH_HEX_FAINT);
    lv_obj_align(el, LV_ALIGN_CENTER, 0, 0);

    /* Row 2: This computer (exit right, green) -> Studio-PC (enter left, teal) */
    lv_obj_t *r2 = th_flat(grid);
    lv_obj_set_width(r2, lv_pct(100));
    lv_obj_set_style_align(r2, LV_ALIGN_CENTER, 0);
    lv_obj_set_flex_align(r2, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    ui_monitor_opts_t o_self = { 1, 0, 1, 1, 0, 0, 0 };
    tile_add(r2, "DESKTOP-STUDIO", &o_self);
    ui_monitor_opts_t o_studio = { 0, 0, 0, 0, 1, 0, 0 };
    tile_add(r2, "Studio-PC", &o_studio);

    /* ---- Crossing edges ---------------------------------------------- */
    th_hairline(page);
    lv_obj_t *chead = th_flat(page);
    lv_obj_set_width(chead, lv_pct(100));
    lv_obj_set_height(chead, 28);
    lv_obj_set_style_pad_column(chead, 12, 0);
    th_label(chead, "Crossing edges", &lv_font_montserrat_20, TH_HEX_TEXT);
    edge_value_lbl = th_label(chead, "Mirror", &lv_font_montserrat_16, TH_HEX_GREEN);
    th_spacer(chead);

    lv_obj_t *picker = th_flat(page);
    lv_obj_set_width(picker, lv_pct(100));
    lv_obj_set_height(picker, 78);
    lv_obj_set_style_pad_column(picker, 12, 0);
    edge_card(picker, "Single edge", "Only the facing edges connect.", 0, &edge_single_card);
    edge_card(picker, "Mirror (double)", "Both edges cross; far edge wraps around.", 1, &edge_mirror_card);
    th_spacer(picker);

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
        &lv_font_montserrat_14, TH_HEX_FAINT);
    lv_obj_set_width(mnote, lv_pct(100));
    lv_label_set_long_mode(mnote, LV_LABEL_LONG_WRAP);

    /* ---- Allowed connections (read-only mirror of the book) ---------- */
    lv_obj_t *ahead = th_flat(page);
    lv_obj_set_width(ahead, lv_pct(100));
    lv_obj_set_height(ahead, 26);
    th_label(ahead, "Allowed connections", &lv_font_montserrat_18, TH_HEX_TEXT_2);
    th_spacer(ahead);

    int n = 0;
    const backend_peer_t *nearby = backend_stub_nearby(&n);
    for(int i = 0; i < n; i++) {
        ui_widgets_peer_row(page, i + 2, nearby[i].name, nearby[i].address,
                            nearby[i].connected && nearby[i].driving);
    }

    return page;
}
