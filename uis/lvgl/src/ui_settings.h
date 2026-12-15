#ifndef UI_SETTINGS_H
#define UI_SETTINGS_H

#include "lvgl.h"

/* Settings page: This computer section, General toggles, Allowed
 * connections rows, Advanced (fingerprint/layout/logs) and Guide entry.
 * Screens-only, mock data. */

lv_obj_t *ui_settings_create(lv_obj_t *parent);
void ui_settings_scroll_to_mouse(void);

#endif /* UI_SETTINGS_H */
