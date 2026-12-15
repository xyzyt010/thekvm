#ifndef THEME_C_H
#define THEME_C_H

#include "lvgl.h"

/* ---------------------------------------------------------------------
 * DESIGN C - exact copy of the production Slint theme (kvm-ui Theme).
 * ONE canvas #1c1c1c everywhere (bg = surface = surface-2 = surface-3);
 * structure comes from 1px borders #323232, never filled panel stacks
 * or shadows. Hover #262626, border-strong #4a4a4a. ONE green accent
 * (#22c55e primary fill, #34d399 accent, #14532d panel, #1f5136 border,
 * #dcfce7 accent-text). Light palette mirrors Slint Theme.light.
 * ------------------------------------------------------------------- */
#define TH_HEX_BG             0x1C1C1C  /* the one canvas */
#define TH_HEX_PANEL          0x1C1C1C  /* same canvas (border defines cards) */
#define TH_HEX_PANEL_RAISED   0x262626  /* hover */
#define TH_HEX_HOVER          0x262626
#define TH_HEX_BORDER         0x323232  /* hairline border */
#define TH_HEX_BORDER_STRONG  0x4A4A4A
#define TH_HEX_TEXT           0xF3F4F6
#define TH_HEX_TEXT_2         0xE5E7EB
#define TH_HEX_MUTED          0x8B949E
#define TH_HEX_FAINT          0x9CA3AF
#define TH_HEX_GREEN          0x22C55E  /* accent-strong / primary fill */
#define TH_HEX_ACCENT         0x34D399
#define TH_HEX_ACCENT_PANEL   0x14532D
#define TH_HEX_ACCENT_BORDER  0x1F5136
#define TH_HEX_ACCENT_TEXT    0xDCFCE7
#define TH_HEX_ACCENT_BG      0x14231A
#define TH_HEX_GREEN_TEXT     0x052E16  /* near-black text on green fill */
#define TH_HEX_GREEN_DIM      0x14532D  /* dim green fills (radar rings) */
#define TH_HEX_BLUE           0x4A6CFF  /* legacy monitor self-bezel (being retired) */
#define TH_HEX_NAVY           0x1D2B3A  /* legacy (being retired) */
#define TH_HEX_TEAL           0x5EEAD4  /* entry-edge bars */
#define TH_HEX_AMBER          0xF59E0B  /* pairing warning text */
#define TH_HEX_RED            0xDC2626  /* Deny / danger */
#define TH_HEX_DOT_IDLE       0x8A8F98
#define TH_HEX_TRACK_OFF      0x4A4A4A  /* switch off track = border-strong */

static inline lv_color_t th_color(uint32_t hex) { return lv_color_hex(hex); }

/* Font weights, Slint-style (400/500/600/700/800). */
enum {
    TH_FONT_REGULAR  = 400,
    TH_FONT_MEDIUM   = 500,
    TH_FONT_SEMIBOLD = 600,
    TH_FONT_BOLD     = 700,
    TH_FONT_XBOLD    = 800,
};

/* Exact-size vector font (TinyTTF system sans; Montserrat fallback).
 * `px` is the LOGICAL size (Slint px); the SDL driver sets the scale
 * (pixel/logical) once at init via th_set_font_scale so glyphs render
 * at real resolution. Cached; never freed. */
void th_set_font_scale(float scale);
lv_font_t *th_font(int px, int weight);
lv_font_t *th_font_mono(int px);
/* Symbol font (Segoe UI Symbol: gear, warning sign, arrows). */
lv_font_t *th_font_symbol(int px);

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
