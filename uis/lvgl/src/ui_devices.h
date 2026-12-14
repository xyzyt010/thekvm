#ifndef UI_DEVICES_H
#define UI_DEVICES_H

#include "lvgl.h"

/* Devices page: spatial screen-arrangement grid (monitor tiles with lit
 * crossing edges), Single/Mirror edge picker, multi-node grid toggles,
 * and the allowed-connections list. Screens-only, mock data. */

lv_obj_t *ui_devices_create(lv_obj_t *parent);

#endif /* UI_DEVICES_H */
