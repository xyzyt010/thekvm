#ifndef UI_APP_H
#define UI_APP_H

#include "lvgl.h"

/* App shell: brand + top tab bar (DESIGN C navigation), four pages,
 * slim status bar at the bottom, pairing overlay on the top layer. */

enum {
    UI_PAGE_CONNECT = 0,
    UI_PAGE_DEVICES = 1,
    UI_PAGE_SETTINGS = 2,
    UI_PAGE_GUIDE = 3,
    UI_PAGE_COUNT = 4
};

void ui_app_build(void);
void ui_app_show_page(int page_index);
int ui_app_current_page(void);

/* Bottom status line (mock feedback for toggles/buttons). */
void ui_app_set_status(const char *text);

#endif /* UI_APP_H */
