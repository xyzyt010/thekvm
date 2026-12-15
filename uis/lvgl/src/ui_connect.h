#ifndef UI_CONNECT_H
#define UI_CONNECT_H

#include "lvgl.h"

/* Connect page: Nearby devices card (device dropdown, role dropdown,
 * Scan, status line, Connect/Disconnect), This computer row and the
 * Connected Computers list. Screens-only: all state here is mock. */

lv_obj_t *ui_connect_create(lv_obj_t *parent);

/* Pairing dialog outcomes (called from ui_pairing). */
void ui_connect_on_pairing_allowed(void);
void ui_connect_on_pairing_denied(void);

/* Settings page rename hook: updates the "This computer" row. */
void ui_connect_set_self_name(const char *name);

/* Open the role dropdown popup (screenshot harness: --screen=rolepopup). */
void ui_connect_open_role_popup(void);

#endif /* UI_CONNECT_H */
