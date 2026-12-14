#ifndef UI_PAIRING_H
#define UI_PAIRING_H

#include "lvgl.h"

/* Pairing approval dialog with the six-digit verification code.
 * Shown as a modal overlay (top layer). Allow/Deny report back to the
 * Connect screen (ui_connect_on_pairing_*); the real backend will
 * replace those callbacks with daemon pairing RPCs. */

void ui_pairing_create(void);

/* incoming != 0: someone else is asking us ("Incoming pairing").
 * incoming == 0: we asked them to connect ("compare codes"). */
void ui_pairing_show(const char *peer_name, const char *address, int incoming);
void ui_pairing_hide(void);

#endif /* UI_PAIRING_H */
