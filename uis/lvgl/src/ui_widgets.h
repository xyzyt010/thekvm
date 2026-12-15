#ifndef UI_WIDGETS_H
#define UI_WIDGETS_H

#include "lvgl.h"

/* Shared DESIGN C building blocks used by more than one screen. */

/* Small round status dot. */
lv_obj_t *ui_widgets_dot(lv_obj_t *parent, uint32_t color_hex, int32_t size);
/* Filled-white (active) / hollow grey ring (idle) status dot. */
lv_obj_t *ui_widgets_dot_state(lv_obj_t *parent, int active, int32_t size);
void ui_widgets_dot_set(lv_obj_t *o, int active);

/* Label + switch row. The callback fires on VALUE_CHANGED with the row
 * label attached, so screens can report "X: on/off (mock)" uniformly.
 * `user_data` is passed through untouched. */
typedef void (*ui_toggle_cb_t)(void *user_data, const char *label, int checked);
lv_obj_t *ui_widgets_toggle_row(lv_obj_t *parent, const char *label, int checked,
                                ui_toggle_cb_t cb, void *user_data);

/* Monitor tile for the Devices spatial grid: bezel (navy for this
 * computer, near-black otherwise), screen, neck, base, power LED and
 * optional lit edge bars (green = exit, teal = entry). */
typedef struct {
    int is_self;     /* navy bezel + green-tinted screen */
    int dimmed;      /* powered-off look (no LED, grey screen) */
    int led_green;   /* power LED lit green (holds the cursor) */
    int exit_right;  /* green bar on the right screen edge */
    int enter_left;  /* teal bar on the left screen edge */
    int exit_top;    /* green bar on the top screen edge */
    int enter_bottom;/* teal bar on the bottom screen edge */
    int exit_left;   /* green bar on the left screen edge */
    int enter_right; /* teal bar on the right screen edge */
    int exit_bottom; /* green bar on the bottom screen edge */
    int enter_top;   /* teal bar on the top screen edge */
    const char *title; /* NULL = "THIS PC"/"LINKED" by is_self (guide overrides) */
} ui_monitor_opts_t;

lv_obj_t *ui_widgets_monitor_tile(lv_obj_t *parent, const char *name,
                                  const ui_monitor_opts_t *opts);

/* Show/hide a monitor tile's horizontal edge bars + chevrons (the mesh
 * flips a tile's lit side when the arrangement swaps). */
void ui_widgets_monitor_tile_set_edges(lv_obj_t *tile, int exit_left,
                                       int exit_right, int enter_left,
                                       int enter_right);

/* Device-row used by Connected Computers / Allowed connections:
 * [dot] "N." name address. */
lv_obj_t *ui_widgets_peer_row(lv_obj_t *parent, int number, const char *name,
                              const char *address, int driving);

#endif /* UI_WIDGETS_H */
