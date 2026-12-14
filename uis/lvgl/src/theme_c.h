#ifndef THEME_C_H
#define THEME_C_H

#include "lvgl.h"

/* ---------------------------------------------------------------------
 * DESIGN C - minimal dark theme.
 * Near-black canvas, hairline borders, ONE green accent (#22c55e) plus a
 * blue secondary (#4a6cff), flat widgets, ample padding. Structure comes
 * from 1px borders, never from drop shadows or filled panel stacks.
 * ------------------------------------------------------------------- */
#define TH_HEX_BG             0x0A0A0B  /* near-black canvas */
#define TH_HEX_PANEL          0x111113  /* card fill (hairline-bound) */
#define TH_HEX_PANEL_RAISED   0x17181C  /* hover / raised rows */
#define TH_HEX_BORDER         0x26262C  /* hairline border */
#define TH_HEX_BORDER_STRONG  0x3A3B44
#define TH_HEX_TEXT           0xF3F4F6
#define TH_HEX_TEXT_2         0xD7DAE0
#define TH_HEX_MUTED          0x9CA3AF
#define TH_HEX_FAINT         0x6E7683
#define TH_HEX_GREEN          0x22C55E  /* the single accent */
#define TH_HEX_GREEN_TEXT     0x052E16  /* near-black text on green fill */
#define TH_HEX_GREEN_DIM      0x14532D  /* dim green fills (radar rings) */
#define TH_HEX_BLUE           0x4A6CFF  /* secondary accent / brand mark */
#define TH_HEX_NAVY           0x1D2B3A  /* canonical mark navy */
#define TH_HEX_TEAL           0x5EEAD4  /* entry-edge bars */
#define TH_HEX_AMBER          0xF59E0B  /* pairing warning text */
#define TH_HEX_RED            0xDC2626  /* Deny / danger */
#define TH_HEX_DOT_IDLE       0x8A8F98
#define TH_HEX_TRACK_OFF      0x2A2D33  /* switch off track */

static inline lv_color_t th_color(uint32_t hex) { return lv_color_hex(hex); }

/* Button kinds for th_apply_button / th_button. */
enum { TH_BTN_SECONDARY = 0, TH_BTN_PRIMARY = 1, TH_BTN_DANGER = 2 };

/* Flat card: panel fill, 1px hairline border, small radius, no shadow. */
void th_apply_card(lv_obj_t *obj);
/* Transparent flat container (no fill, no border, no shadow). */
void th_apply_flat(lv_obj_t *obj);
/* Style a button + its (single) label child. Label must exist first. */
void th_apply_button(lv_obj_t *btn, int kind);
void th_apply_dropdown(lv_obj_t *dd);
void th_apply_switch(lv_obj_t *sw);
void th_apply_checkbox(lv_obj_t *cb);
void th_apply_textarea(lv_obj_t *ta);

/* Convenience constructors used by every screen. */
lv_obj_t *th_label(lv_obj_t *parent, const char *text, const lv_font_t *font, uint32_t color_hex);
lv_obj_t *th_button(lv_obj_t *parent, const char *text, int kind, int32_t w, int32_t h);
lv_obj_t *th_card(lv_obj_t *parent);        /* flat flex-column card, pad 16 */
lv_obj_t *th_flat(lv_obj_t *parent);        /* flat flex-row container */
lv_obj_t *th_spacer(lv_obj_t *parent);      /* flex-grow spacer */
lv_obj_t *th_hairline(lv_obj_t *parent);    /* 1px horizontal rule */

#endif /* THEME_C_H */
