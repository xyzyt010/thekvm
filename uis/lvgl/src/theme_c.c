#include "theme_c.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* DESIGN C styles. Every widget gets explicit local styles (local style
 * properties outrank the LVGL default theme), so the default theme's
 * blue buttons / shadows never show through. */

/* ---- Exact-size vector fonts (TinyTTF) ---------------------------------
 * Production Slint renders in the platform UI sans at exact px sizes
 * and true weights (400/500/600/700/800). The built-in Montserrat set
 * is Medium-only with even sizes, which is the single largest cause of
 * the LVGL text looking wrong. th_font() loads the system sans
 * (Segoe UI on Windows; Noto Sans / Ubuntu / Liberation / DejaVu on
 * Linux) at the exact requested px, scaled by the display pixel ratio
 * set once at SDL init.
 *
 * The TTF bytes are read with stdio and handed to
 * lv_tiny_ttf_create_data(), NOT lv_tiny_ttf_create_file(): the file
 * variant goes through LVGL's lv_fs layer, which requires an enabled,
 * registered FS driver letter (LV_USE_FS_STDIO) — without it EVERY
 * font silently failed to load and the whole UI fell back to the
 * coarse Montserrat bitmaps on both Windows and Linux. */
static float font_scale = 1.0f;

void th_set_font_scale(float scale)
{
    if(scale > 0.5f && scale < 3.0f) font_scale = scale;
}

typedef struct {
    int px;
    int weight;
    int mono;
    lv_font_t *font;
} th_font_entry_t;

static th_font_entry_t font_cache[96];
static int font_cache_n;

static const lv_font_t *montserrat_fallback(int px)
{
    if(px <= 13) return &lv_font_montserrat_12;
    if(px <= 15) return &lv_font_montserrat_14;
    if(px <= 17) return &lv_font_montserrat_16;
    if(px <= 19) return &lv_font_montserrat_18;
    if(px <= 22) return &lv_font_montserrat_20;
    if(px <= 26) return &lv_font_montserrat_24;
    if(px <= 30) return &lv_font_montserrat_28;
    return &lv_font_montserrat_32;
}

/* Font "styles" indexed into the candidate table below. */
enum {
    TH_FS_REGULAR = 0,
    TH_FS_SEMIBOLD,
    TH_FS_BOLD,
    TH_FS_XBOLD,
    TH_FS_MONO,
    TH_FS_MONO_BOLD,
    TH_FS_SYMBOL,
    TH_FS_COUNT,
};

/* Candidate paths per style, in preference order. Windows uses the
 * production Slint look (Segoe UI: Regular / Semibold / Bold / Black
 * for 800, Consolas, Segoe UI Symbol). Linux starts with Noto Sans
 * (what fc-match sans-serif resolves to on Mint, so Slint's default
 * sans is the same face) and falls through the common distro faces. */
static const char *const *font_candidates(int style)
{
#ifdef _WIN32
    static const char *const reg[] = { "C:\\Windows\\Fonts\\segoeui.ttf", NULL };
    static const char *const semi[] = {
        "C:\\Windows\\Fonts\\seguisb.ttf",
        "C:\\Windows\\Fonts\\segoeuib.ttf",
        "C:\\Windows\\Fonts\\segoeui.ttf",
        NULL
    };
    static const char *const bold[] = {
        "C:\\Windows\\Fonts\\segoeuib.ttf",
        "C:\\Windows\\Fonts\\seguisb.ttf",
        NULL
    };
    static const char *const xbold[] = {
        "C:\\Windows\\Fonts\\seguibl.ttf",
        "C:\\Windows\\Fonts\\segoeuib.ttf",
        NULL
    };
    static const char *const mono[] = { "C:\\Windows\\Fonts\\consola.ttf", NULL };
    static const char *const mono_bold[] = {
        "C:\\Windows\\Fonts\\consolab.ttf",
        "C:\\Windows\\Fonts\\consola.ttf",
        NULL
    };
    static const char *const symbol[] = {
        "C:\\Windows\\Fonts\\seguisym.ttf",
        "C:\\Windows\\Fonts\\segoeui.ttf",
        NULL
    };
#else
    static const char *const reg[] = {
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
        NULL
    };
    static const char *const semi[] = {
        "/usr/share/fonts/truetype/noto/NotoSans-SemiBold.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/truetype/ubuntu/Ubuntu-M.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/liberation2/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/dejavu/DejaVuSans-Bold.ttf",
        NULL
    };
    static const char *const bold[] = {
        "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/truetype/ubuntu/Ubuntu-B.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/liberation2/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/dejavu/DejaVuSans-Bold.ttf",
        NULL
    };
    static const char *const xbold[] = {
        "/usr/share/fonts/truetype/noto/NotoSans-Black.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/truetype/ubuntu/Ubuntu-B.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/liberation2/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/dejavu/DejaVuSans-Bold.ttf",
        NULL
    };
    static const char *const mono[] = {
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
        "/usr/share/fonts/truetype/ubuntu/UbuntuMono-R.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf",
        NULL
    };
    static const char *const mono_bold[] = {
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationMono-Bold.ttf",
        "/usr/share/fonts/truetype/ubuntu/UbuntuMono-B.ttf",
        NULL
    };
    static const char *const symbol[] = {
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansSymbols-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        NULL
    };
#endif
    switch(style) {
        case TH_FS_SEMIBOLD: return semi;
        case TH_FS_BOLD: return bold;
        case TH_FS_XBOLD: return xbold;
        case TH_FS_MONO: return mono;
        case TH_FS_MONO_BOLD: return mono_bold;
        case TH_FS_SYMBOL: return symbol;
        default: return reg;
    }
}

static int font_style_for(int weight, int mono)
{
    if(mono == 2) return TH_FS_SYMBOL;
    if(mono) return weight >= TH_FONT_BOLD ? TH_FS_MONO_BOLD : TH_FS_MONO;
    if(weight >= TH_FONT_XBOLD) return TH_FS_XBOLD;
    if(weight >= TH_FONT_BOLD) return TH_FS_BOLD;
    if(weight >= TH_FONT_SEMIBOLD) return TH_FS_SEMIBOLD;
    return TH_FS_REGULAR;
}

/* One loaded TTF blob per style (kept alive: TinyTTF references the
 * buffer, it does not copy it). */
static unsigned char *font_blob[TH_FS_COUNT];
static size_t font_blob_len[TH_FS_COUNT];
static int font_blob_tried[TH_FS_COUNT];

static unsigned char *read_font_blob(const char *path, size_t *len_out)
{
    FILE *f = fopen(path, "rb");
    if(!f) return NULL;
    if(fseek(f, 0, SEEK_END) != 0) { fclose(f); return NULL; }
    long len = ftell(f);
    if(len <= 0 || len > 32 * 1024 * 1024) { fclose(f); return NULL; }
    if(fseek(f, 0, SEEK_SET) != 0) { fclose(f); return NULL; }
    unsigned char *buf = (unsigned char *)malloc((size_t)len);
    if(!buf) { fclose(f); return NULL; }
    size_t got = fread(buf, 1, (size_t)len, f);
    fclose(f);
    if(got != (size_t)len) { free(buf); return NULL; }
    *len_out = (size_t)len;
    return buf;
}

static unsigned char *font_blob_for(int style, size_t *len_out)
{
    *len_out = 0;
    if(style < 0 || style >= TH_FS_COUNT) return NULL;
    if(!font_blob_tried[style]) {
        font_blob_tried[style] = 1;
        const char *const *paths = font_candidates(style);
        for(int i = 0; paths[i]; i++) {
            size_t len = 0;
            unsigned char *data = read_font_blob(paths[i], &len);
            if(data) {
                font_blob[style] = data;
                font_blob_len[style] = len;
                fprintf(stderr, "thekvm-ui-lvgl: font[%d] = %s (%u bytes)\n",
                        style, paths[i], (unsigned)len);
                break;
            }
        }
        if(!font_blob[style]) {
            fprintf(stderr, "thekvm-ui-lvgl: font[%d] unavailable; Montserrat fallback\n", style);
        }
    }
    if(font_blob[style]) *len_out = font_blob_len[style];
    return font_blob[style];
}

static lv_font_t *th_font_impl(int px, int weight, int mono)
{
    for(int i = 0; i < font_cache_n; i++) {
        if(font_cache[i].px == px && font_cache[i].weight == weight &&
           font_cache[i].mono == mono) {
            return font_cache[i].font;
        }
    }
    int scaled = (int)(px * font_scale + 0.5f);
    if(scaled < 6) scaled = 6;
    lv_font_t *f = NULL;
#if LV_USE_TINY_TTF
    {
        int style = font_style_for(weight, mono);
        size_t len = 0;
        unsigned char *data = font_blob_for(style, &len);
        if(data && len > 0) {
            f = lv_tiny_ttf_create_data(data, len, scaled);
        }
    }
#endif
    if(!f) f = (lv_font_t *)montserrat_fallback(px);
    if(font_cache_n < (int)(sizeof(font_cache) / sizeof(font_cache[0]))) {
        font_cache[font_cache_n].px = px;
        font_cache[font_cache_n].weight = weight;
        font_cache[font_cache_n].mono = mono;
        font_cache[font_cache_n].font = f;
        font_cache_n++;
    }
    return f;
}

lv_font_t *th_font(int px, int weight) { return th_font_impl(px, weight, 0); }
lv_font_t *th_font_mono(int px) { return th_font_impl(px, TH_FONT_REGULAR, 1); }
lv_font_t *th_font_symbol(int px) { return th_font_impl(px, TH_FONT_REGULAR, 2); }

void th_apply_card(lv_obj_t *obj)
{
    lv_obj_set_style_bg_color(obj, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(obj, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(obj, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_width(obj, 1, 0);
    lv_obj_set_style_radius(obj, 10, 0);
    /* Production is flat: no shadows anywhere (Slint canvas parity). */
    lv_obj_set_style_shadow_width(obj, 0, 0);
}

void th_apply_flat(lv_obj_t *obj)
{
    lv_obj_set_style_bg_opa(obj, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(obj, 0, 0);
    lv_obj_set_style_radius(obj, 0, 0);
    lv_obj_set_style_shadow_width(obj, 0, 0);
    lv_obj_set_style_pad_all(obj, 0, 0);
}

void th_apply_button(lv_obj_t *btn, int kind)
{
    /* Slint KvmButton anatomy: radius 8, label 15px/600, pressed =
     * border-strong for ALL kinds, disabled = 55% opacity. */
    uint32_t bg = TH_HEX_PANEL;
    uint32_t bd = TH_HEX_BORDER_STRONG;
    uint32_t fg = TH_HEX_TEXT;

    if(kind == TH_BTN_PRIMARY) {
        bg = TH_HEX_GREEN; bd = TH_HEX_GREEN; fg = TH_HEX_GREEN_TEXT;
    } else if(kind == TH_BTN_DANGER) {
        bg = TH_HEX_RED; bd = TH_HEX_RED; fg = 0xFFFFFF;
    }

    lv_obj_set_style_bg_color(btn, th_color(bg), 0);
    lv_obj_set_style_bg_opa(btn, LV_OPA_COVER, 0);
    lv_obj_set_style_bg_color(btn, th_color(TH_HEX_BORDER_STRONG), LV_STATE_PRESSED);
    if(kind != TH_BTN_PRIMARY) {
        lv_obj_set_style_bg_color(btn, th_color(TH_HEX_HOVER), LV_STATE_HOVERED);
    }
    lv_obj_set_style_opa(btn, 140, LV_STATE_DISABLED);
    lv_obj_set_style_border_color(btn, th_color(TH_HEX_ACCENT), LV_STATE_FOCUSED);
    lv_obj_set_style_border_color(btn, th_color(bd), 0);
    lv_obj_set_style_border_width(btn, 1, 0);
    lv_obj_set_style_radius(btn, 8, 0);
    lv_obj_set_style_shadow_width(btn, 0, 0);
    lv_obj_set_style_pad_all(btn, 0, 0);

    lv_obj_t *lbl = lv_obj_get_child(btn, 0);
    if(lbl) {
        lv_obj_set_style_text_color(lbl, th_color(fg), 0);
        lv_obj_set_style_text_font(lbl, th_font(15, TH_FONT_SEMIBOLD), 0);
        lv_obj_align(lbl, LV_ALIGN_CENTER, 0, 0);
    }
}

void th_apply_dropdown(lv_obj_t *dd)
{
    lv_obj_set_style_bg_color(dd, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(dd, LV_OPA_COVER, 0);
    lv_obj_set_style_bg_color(dd, th_color(TH_HEX_PANEL_RAISED), LV_STATE_PRESSED);
    lv_obj_set_style_border_color(dd, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_color(dd, th_color(TH_HEX_ACCENT), LV_STATE_FOCUSED);
    lv_obj_set_style_border_width(dd, 1, 0);
    lv_obj_set_style_radius(dd, 8, 0);
    lv_obj_set_style_shadow_width(dd, 0, 0);
    lv_obj_set_style_text_color(dd, th_color(TH_HEX_TEXT), 0);
    lv_obj_set_style_text_font(dd, th_font(15, TH_FONT_SEMIBOLD), 0);
    lv_obj_set_style_pad_left(dd, 14, 0);
    lv_obj_set_style_pad_right(dd, 10, 0);

    /* Arrow glyph (indicator part). The built-in Montserrat font owns
     * LVGL's LV_SYMBOL_DOWN private-use glyph; the system TinyTTF faces
     * do not, so using th_font() here rendered a tofu box. */
    lv_obj_set_style_text_color(dd, th_color(TH_HEX_MUTED), LV_PART_INDICATOR);
    lv_obj_set_style_text_font(dd, &lv_font_montserrat_16, LV_PART_INDICATOR);

    /* Open list: same flat card language. */
    lv_obj_t *list = lv_dropdown_get_list(dd);
    if(list) {
        lv_obj_set_style_bg_color(list, th_color(TH_HEX_PANEL), 0);
        lv_obj_set_style_bg_opa(list, LV_OPA_COVER, 0);
        lv_obj_set_style_border_color(list, th_color(TH_HEX_BORDER_STRONG), 0);
        lv_obj_set_style_border_width(list, 1, 0);
        lv_obj_set_style_radius(list, 10, 0);
        lv_obj_set_style_shadow_width(list, 0, 0);
        lv_obj_set_style_text_color(list, th_color(TH_HEX_TEXT_2), 0);
        lv_obj_set_style_text_font(list, th_font(15, TH_FONT_MEDIUM), 0);
        lv_obj_set_style_bg_color(list, th_color(TH_HEX_PANEL_RAISED), LV_STATE_CHECKED);
        lv_obj_set_style_pad_all(list, 4, 0);
    }
}

void th_apply_switch(lv_obj_t *sw)
{
    /* Selector with explicit part+state (uint32 casts keep MSVC quiet). */
    const lv_style_selector_t checked_main =
        (lv_style_selector_t)((uint32_t)LV_PART_MAIN | (uint32_t)LV_STATE_CHECKED);
    /* The default theme's switch track colours (blue/grey) outrank plain
     * local styles for this widget in LVGL 9.3, so drop theme styles and
     * restyle from scratch (track, checked track, knob). */
    lv_obj_remove_style_all(sw);
    lv_obj_set_width(sw, 48);
    lv_obj_set_height(sw, 28);
    /* Knob position/size in LVGL's switch is driven by the MAIN part's
     * padding: knob width = track width - pad_left - pad_right. The
     * default theme exploits this (asymmetric pads per state, swapped
     * when checked); replicate it with a 24px knob in a 52px track. */
    lv_obj_set_style_pad_top(sw, 3, 0);
    lv_obj_set_style_pad_bottom(sw, 3, 0);
    lv_obj_set_style_pad_left(sw, 3, 0);
    lv_obj_set_style_pad_right(sw, 23, 0);
    lv_obj_set_style_pad_left(sw, 23, checked_main);
    lv_obj_set_style_pad_right(sw, 3, checked_main);
    lv_obj_set_style_bg_color(sw, th_color(TH_HEX_TRACK_OFF), 0);
    lv_obj_set_style_bg_opa(sw, LV_OPA_COVER, 0);
    lv_obj_set_style_bg_color(sw, th_color(TH_HEX_GREEN), checked_main);
    lv_obj_set_style_bg_opa(sw, LV_OPA_COVER, checked_main);
    lv_obj_set_style_border_width(sw, 0, 0);
    lv_obj_set_style_radius(sw, 14, 0);
    lv_obj_set_style_shadow_width(sw, 0, 0);
    /* Knob */
    lv_obj_set_style_bg_color(sw, th_color(0xFFFFFF), LV_PART_INDICATOR);
    lv_obj_set_style_bg_opa(sw, LV_OPA_COVER, LV_PART_INDICATOR);
    lv_obj_set_style_radius(sw, 12, LV_PART_INDICATOR);
    lv_obj_set_style_border_width(sw, 0, LV_PART_INDICATOR);
}

void th_apply_checkbox(lv_obj_t *cb)
{
    lv_obj_set_style_text_color(cb, th_color(TH_HEX_TEXT_2), 0);
    lv_obj_set_style_text_font(cb, th_font(16, TH_FONT_REGULAR), 0);
    lv_obj_set_style_pad_column(cb, 10, 0);
    /* Box (indicator part) */
    lv_obj_set_style_bg_color(cb, th_color(TH_HEX_PANEL), LV_PART_INDICATOR);
    lv_obj_set_style_border_color(cb, th_color(TH_HEX_BORDER_STRONG), LV_PART_INDICATOR);
    lv_obj_set_style_border_width(cb, 1, LV_PART_INDICATOR);
    lv_obj_set_style_radius(cb, 6, LV_PART_INDICATOR);
    lv_obj_set_style_bg_color(cb, th_color(TH_HEX_GREEN),
        (lv_style_selector_t)((uint32_t)LV_PART_INDICATOR | (uint32_t)LV_STATE_CHECKED));
    lv_obj_set_style_border_color(cb, th_color(TH_HEX_GREEN),
        (lv_style_selector_t)((uint32_t)LV_PART_INDICATOR | (uint32_t)LV_STATE_CHECKED));
    lv_obj_set_style_text_color(cb, th_color(TH_HEX_GREEN_TEXT),
        (lv_style_selector_t)((uint32_t)LV_PART_INDICATOR | (uint32_t)LV_STATE_CHECKED));
}

void th_apply_textarea(lv_obj_t *ta)
{
    lv_obj_set_style_bg_color(ta, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(ta, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(ta, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_width(ta, 1, 0);
    lv_obj_set_style_radius(ta, 8, 0);
    lv_obj_set_style_shadow_width(ta, 0, 0);
    lv_obj_set_style_text_color(ta, th_color(TH_HEX_TEXT), 0);
    lv_obj_set_style_text_font(ta, th_font(16, TH_FONT_REGULAR), 0);
    lv_obj_set_style_text_color(ta, th_color(TH_HEX_FAINT),
        (lv_style_selector_t)((uint32_t)LV_PART_MAIN | (uint32_t)LV_STATE_DISABLED));
    lv_obj_set_style_pad_left(ta, 12, 0);
    lv_obj_set_style_pad_right(ta, 12, 0);
    lv_obj_set_style_border_color(ta, th_color(TH_HEX_ACCENT), LV_STATE_FOCUSED);
    lv_obj_set_style_border_color(ta, th_color(TH_HEX_GREEN), LV_PART_CURSOR);
    lv_obj_set_style_bg_color(ta, th_color(TH_HEX_GREEN), LV_PART_CURSOR);
    lv_obj_set_style_width(ta, 2, LV_PART_CURSOR);
    /* Single-line Slint fields never draw a scrollbar gutter; LVGL's
     * default textarea scrollbar was the stray vertical bar at the right
     * edge of every input. */
    lv_obj_set_scrollbar_mode(ta, LV_SCROLLBAR_MODE_OFF);
}

lv_obj_t *th_label(lv_obj_t *parent, const char *text, const lv_font_t *font, uint32_t color_hex)
{
    lv_obj_t *lbl = lv_label_create(parent);
    lv_label_set_text(lbl, text ? text : "");
    lv_obj_set_style_text_color(lbl, th_color(color_hex), 0);
    lv_obj_set_style_text_font(lbl, font, 0);
    lv_obj_set_style_text_line_space(lbl, 3, 0);
    return lbl;
}

lv_obj_t *th_button(lv_obj_t *parent, const char *text, int kind, int32_t w, int32_t h)
{
    lv_obj_t *btn = lv_button_create(parent);
    lv_obj_set_size(btn, w, h);
    lv_label_set_text(lv_label_create(btn), text ? text : "");
    th_apply_button(btn, kind);
    return btn;
}

static lv_obj_t *new_flat_box(lv_obj_t *parent, lv_flex_flow_t flow)
{
    lv_obj_t *o = lv_obj_create(parent);
    th_apply_flat(o);
    lv_obj_set_flex_flow(o, flow);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    return o;
}

lv_obj_t *th_card(lv_obj_t *parent)
{
    lv_obj_t *o = lv_obj_create(parent);
    th_apply_card(o);
    lv_obj_set_flex_flow(o, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_style_pad_all(o, 16, 0);
    lv_obj_set_style_pad_row(o, 12, 0);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    return o;
}

lv_obj_t *th_flat(lv_obj_t *parent)
{
    return new_flat_box(parent, LV_FLEX_FLOW_ROW);
}

lv_obj_t *th_spacer(lv_obj_t *parent)
{
    lv_obj_t *o = lv_obj_create(parent);
    th_apply_flat(o);
    lv_obj_set_size(o, 8, 8);
    lv_obj_set_flex_grow(o, 1);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    return o;
}

lv_obj_t *th_hairline(lv_obj_t *parent)
{
    lv_obj_t *o = lv_obj_create(parent);
    th_apply_flat(o);
    lv_obj_set_style_bg_color(o, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_bg_opa(o, LV_OPA_COVER, 0);
    lv_obj_set_width(o, lv_pct(100));
    lv_obj_set_height(o, 1);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    return o;
}
