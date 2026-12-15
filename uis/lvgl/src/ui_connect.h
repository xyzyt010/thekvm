#ifndef UI_CONNECT_H
#define UI_CONNECT_H

#include "lvgl.h"

/* Connect page: Nearby devices card (device dropdown, role dropdown,
 * Scan, status line, Connect/Disconnect), inline pairing ceremonies,
 * This computer row and the Connected Computers list. Screens-only:
 * all state here is mock. */

lv_obj_t *ui_connect_create(lv_obj_t *parent);

/* Pairing outcomes (inline ceremonies + floating banners call these). */
void ui_connect_on_pairing_allowed(void);
void ui_connect_on_pairing_denied(void);

/* Inline pairing/link surfaces on the Connect page (Slint parity:
 * both directions can be visible at once). */
void ui_connect_show_outgoing(const char *peer_name);
void ui_connect_show_incoming_pairing(const char *peer_name);
void ui_connect_show_incoming_link(const char *peer_name);
void ui_connect_hide_outgoing(void);
void ui_connect_incoming_pairing_approved(void);
void ui_connect_incoming_pairing_denied(void);
void ui_connect_incoming_link_approved(void);
void ui_connect_incoming_link_denied(void);

/* Settings page rename hook: updates the "This computer" row. */
void ui_connect_set_self_name(const char *name);

/* Open the role dropdown popup (screenshot harness: --screen=rolepopup). */
void ui_connect_open_role_popup(void);

#endif /* UI_CONNECT_H */
