#ifndef UI_DEVICES_H
#define UI_DEVICES_H

#include "lvgl.h"

/* Devices page: spatial screen-arrangement grid (monitor tiles with lit
 * crossing edges), Single/Mirror edge picker, multi-node grid toggles,
 * and the allowed-connections list. Screens-only, mock data. */

lv_obj_t *ui_devices_create(lv_obj_t *parent);

/* Screenshot-harness helpers: open a row's overflow menu / the rename
 * editor and scroll the row into view (--screen=allowed / =rename). */
void ui_devices_show_overflow(int idx);
void ui_devices_open_rename(int idx);
void ui_devices_show_details(int idx);
void ui_devices_show_confirm(int idx);
void ui_devices_open_discovery(int finished);

#endif /* UI_DEVICES_H */
