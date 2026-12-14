#ifndef UI_GUIDE_H
#define UI_GUIDE_H

#include "lvgl.h"

/* Guide / onboarding page: radar canvas (page 1) plus five explainer
 * pages (connect, roles, edges, spatial grid, tips) with Back / Skip /
 * Next navigation. Mirrors the Slint guide's six pages. */

lv_obj_t *ui_guide_create(lv_obj_t *parent);

#endif /* UI_GUIDE_H */
