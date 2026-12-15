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

/* Grid slots (2 rows x 2): computers only — Android is a controller
 * and never occupies a grid cell. Tiles drag sideways to swap with
 * their row neighbour; double-click swaps too; single click selects. */
typedef struct {
    lv_obj_t *tile;
    lv_obj_t *label;
    char name[48];
} grid_slot_t;

static grid_slot_t slots[4];
static int drag_slot = -1;
static int drag_start_x, drag_start_y, drag_dx, drag_dy, drag_moved;

static lv_obj_t *find_label_by_text(lv_obj_t *obj, const char *text)
{
    if(lv_obj_check_type(obj, &lv_label_class)) {
        const char *t = lv_label_get_text(obj);
        if(t && strcmp(t, text) == 0) return obj;
    }
    uint32_t n = lv_obj_get_child_count(obj);
    for(uint32_t i = 0; i < n; i++) {
        lv_obj_t *hit = find_label_by_text(lv_obj_get_child(obj, i), text);
        if(hit) return hit;
    }
    return NULL;
}

static void slot_apply_label(int idx)
{
    if(slots[idx].label)
        lv_label_set_text(slots[idx].label, slots[idx].name[0] ? slots[idx].name : "empty");
}

static void slot_swap(int a, int b)
{
    char tmp[48];
    snprintf(tmp, sizeof(tmp), "%s", slots[a].name);
    snprintf(slots[a].name, sizeof(slots[a].name), "%s", slots[b].name);
    snprintf(slots[b].name, sizeof(slots[b].name), "%s", tmp);
    slot_apply_label(a);
    slot_apply_label(b);
    char buf[160];
    snprintf(buf, sizeof(buf), "Moved %s (mock)", slots[a].name[0] ? slots[a].name : slots[b].name);
    ui_app_set_status(buf);
}

static void slot_events(lv_event_t *e)
{
    int idx = (int)(intptr_t)lv_event_get_user_data(e);
    lv_obj_t *tile = (lv_obj_t *)lv_event_get_target(e);
    lv_event_code_t code = lv_event_get_code(e);
    lv_point_t pt;
    bool have_pt = false;
    lv_indev_t *indev = lv_indev_get_next(NULL);
    if(indev) { lv_indev_get_point(indev, &pt); have_pt = true; }

    if(code == LV_EVENT_PRESSED && have_pt) {
        drag_slot = idx;
        drag_start_x = pt.x; drag_start_y = pt.y;
        drag_dx = drag_dy = 0; drag_moved = 0;
    } else if(code == LV_EVENT_PRESSING && have_pt && drag_slot == idx) {
        drag_dx = pt.x - drag_start_x;
        drag_dy = pt.y - drag_start_y;
        if(abs(drag_dx) + abs(drag_dy) > 6) drag_moved = 1;
        lv_obj_set_style_translate_x(tile, drag_dx, 0);
        lv_obj_set_style_translate_y(tile, drag_dy, 0);
    } else if(code == LV_EVENT_RELEASED) {
        lv_obj_set_style_translate_x(tile, 0, 0);
        lv_obj_set_style_translate_y(tile, 0, 0);
        if(drag_slot == idx && drag_moved && abs(drag_dx) > 48) {
            slot_swap(idx, idx ^ 1);
        }
        drag_slot = -1;
    } else if(code == LV_EVENT_DOUBLE_CLICKED) {
        slot_swap(idx, idx ^ 1);
    } else if(code == LV_EVENT_CLICKED) {
        if(drag_moved) { drag_moved = 0; return; } /* the drag already moved it */
        /* No sticky highlight: Slint borders accent only on hover/drag/
         * cursor-active, never as a persistent selection paint. */
        char buf[128];
        snprintf(buf, sizeof(buf), "Selected %s | drag sideways to move it, double-click to swap",
                 slots[idx].name[0] ? slots[idx].name : "(empty)");
        ui_app_set_status(buf);
    }
}

static void tile_register(int idx, lv_obj_t *tile, const char *name)
{
    slots[idx].tile = tile;
    snprintf(slots[idx].name, sizeof(slots[idx].name), "%s", name);
    slots[idx].label = find_label_by_text(tile, name);
    lv_obj_add_event_cb(tile, slot_events, LV_EVENT_CLICKED, (void *)(intptr_t)idx);
    lv_obj_add_event_cb(tile, slot_events, LV_EVENT_PRESSED, (void *)(intptr_t)idx);
    lv_obj_add_event_cb(tile, slot_events, LV_EVENT_PRESSING, (void *)(intptr_t)idx);
    lv_obj_add_event_cb(tile, slot_events, LV_EVENT_RELEASED, (void *)(intptr_t)idx);
    lv_obj_add_event_cb(tile, slot_events, LV_EVENT_DOUBLE_CLICKED, (void *)(intptr_t)idx);
}

static void tile_add(lv_obj_t *parent, int idx, const char *name, const ui_monitor_opts_t *opts)
{
    lv_obj_t *tile = ui_widgets_monitor_tile(parent, name, opts);
    tile_register(idx, tile, name);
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

    /* Spatial grid: 2 rows. Top row: dimmed neighbour + empty cell.
     * Bottom row: THIS PC (left) facing Studio-PC (right). */
    lv_obj_t *grid = lv_obj_create(page);
    th_apply_card(grid);
    lv_obj_set_flex_flow(grid, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(grid, lv_pct(100));
    lv_obj_set_height(grid, 292);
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
    tile_add(r1, 0, "Living-room-PC", &o_living);
    lv_obj_t *empty = lv_obj_create(r1);
    th_apply_flat(empty);
    lv_obj_set_style_border_color(empty, th_color(TH_HEX_BORDER_STRONG), 0);
    lv_obj_set_style_border_width(empty, 1, 0);
    lv_obj_set_style_radius(empty, 9, 0);
    lv_obj_set_size(empty, 160, 118);
    lv_obj_t *el = th_label(empty, "empty", th_font(14, TH_FONT_REGULAR), TH_HEX_FAINT);
    lv_obj_align(el, LV_ALIGN_CENTER, 0, 0);
    tile_register(1, empty, "");

    /* Row 2: This computer (exit right, green) -> Studio-PC (enter left, teal) */
    lv_obj_t *r2 = th_flat(grid);
    lv_obj_set_width(r2, lv_pct(100));
    lv_obj_set_style_align(r2, LV_ALIGN_CENTER, 0);
    lv_obj_set_flex_align(r2, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    ui_monitor_opts_t o_self = { 1, 0, 1, 1, 0, 0, 0 };
    tile_add(r2, 2, "DESKTOP-STUDIO", &o_self);
    ui_monitor_opts_t o_studio = { 0, 0, 0, 0, 1, 0, 0 };
    tile_add(r2, 3, "Studio-PC", &o_studio);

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
