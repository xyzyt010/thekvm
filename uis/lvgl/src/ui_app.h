#ifndef UI_APP_H
#define UI_APP_H

#include "lvgl.h"

/* App shell (DESIGN C): exact Slint navigation — a 52px title+gear
 * header on the main view only, Settings as a pushed view with its own
 * back header + Devices|General segmented pill, Guide as a pushed view
 * with a back chevron, and a transient 7s notice strip instead of a
 * permanent status bar. UI_PAGE_* indices keep --screen= semantics:
 * DEVICES opens Settings on the Devices segment. */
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

/* Open Guide; back returns to Settings when opened from there. */
void ui_app_open_guide(int from_settings);
void ui_app_guide_back(void);

/* Transient notice strip (auto-hides after 7 s), mock feedback. */
void ui_app_set_status(const char *text);

#endif /* UI_APP_H */
