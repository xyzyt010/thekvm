#include "ui_app.h"
#include "ui_connect.h"
#include "ui_devices.h"
#include "ui_settings.h"
#include "ui_guide.h"
#include "ui_pairing.h"
#include "theme_c.h"
#include "logo_image.h"

/* App shell (DESIGN C): brand mark + top tab bar, page host, status bar.
 * Tab bar is the navigation everywhere - no side rail, no hamburger. */

static lv_obj_t *pages[UI_PAGE_COUNT];
static lv_obj_t *tab_btns[UI_PAGE_COUNT];
static lv_obj_t *tab_underlines[UI_PAGE_COUNT];
static lv_obj_t *tab_labels[UI_PAGE_COUNT];
static lv_obj_t *status_lbl;
static int current_page = UI_PAGE_CONNECT;

static const char *tab_texts[UI_PAGE_COUNT] = {
    "Connect", "Devices", "Settings", "Guide"
};

static void tab_clicked(lv_event_t *e)
{
    int idx = (int)(intptr_t)lv_event_get_user_data(e);
    ui_app_show_page(idx);
}

void ui_app_show_page(int page_index)
{
    if(page_index < 0 || page_index >= UI_PAGE_COUNT) return;
    current_page = page_index;
    for(int i = 0; i < UI_PAGE_COUNT; i++) {
        if(i == page_index) {
            lv_obj_clear_flag(pages[i], LV_OBJ_FLAG_HIDDEN);
            if(tab_underlines[i]) lv_obj_clear_flag(tab_underlines[i], LV_OBJ_FLAG_HIDDEN);
            if(tab_labels[i]) lv_obj_set_style_text_color(tab_labels[i], th_color(TH_HEX_GREEN), 0);
            lv_obj_set_style_bg_color(tab_btns[i], th_color(TH_HEX_PANEL_RAISED), 0);
        } else {
            lv_obj_add_flag(pages[i], LV_OBJ_FLAG_HIDDEN);
            if(tab_underlines[i]) lv_obj_add_flag(tab_underlines[i], LV_OBJ_FLAG_HIDDEN);
            if(tab_labels[i]) lv_obj_set_style_text_color(tab_labels[i], th_color(TH_HEX_MUTED), 0);
            lv_obj_set_style_bg_opa(tab_btns[i], LV_OPA_TRANSP, 0);
        }
    }
}

int ui_app_current_page(void) { return current_page; }

void ui_app_set_status(const char *text)
{
    if(status_lbl && text) lv_label_set_text(status_lbl, text);
}

/* Brand mark: the exact canonical logo -- the Android APK launcher
 * icon raster (android-app mipmap-xxxhdpi/ic_launcher.png), embedded
 * as a generated LVGL image (src/logo_image.c, dist/gen-lvgl-logo.py).
 * No redrawn approximation: same pixels as every other icon. */
static lv_obj_t *brand_mark(lv_obj_t *parent)
{
    lv_obj_t *img = lv_image_create(parent);
    lv_image_set_src(img, &thekvm_logo);
    lv_image_set_scale(img, 96); /* 96x96 raster -> 36x36 (256 = 100%) */
    lv_obj_set_size(img, 36, 36);
    lv_obj_set_style_radius(img, 7, 0);
    lv_obj_set_style_clip_corner(img, true, 0);
    lv_obj_clear_flag(img, LV_OBJ_FLAG_SCROLLABLE);
    return img;
}

void ui_app_build(void)
{
    lv_obj_t *scr = lv_screen_active();
    lv_obj_set_style_bg_color(scr, th_color(TH_HEX_BG), 0);
    lv_obj_set_style_bg_opa(scr, LV_OPA_COVER, 0);
    lv_obj_set_style_pad_all(scr, 0, 0);
    lv_obj_set_style_border_width(scr, 0, 0);

    /* Root column: tab bar / pages / status bar */
    lv_obj_t *root = lv_obj_create(scr);
    th_apply_flat(root);
    lv_obj_set_size(root, lv_pct(100), lv_pct(100));
    lv_obj_set_flex_flow(root, LV_FLEX_FLOW_COLUMN);
    lv_obj_clear_flag(root, LV_OBJ_FLAG_SCROLLABLE);

    /* ---- Top tab bar -------------------------------------------------- */
    lv_obj_t *bar = lv_obj_create(root);
    th_apply_flat(bar);
    lv_obj_set_flex_flow(bar, LV_FLEX_FLOW_ROW);
    lv_obj_set_width(bar, lv_pct(100));
    lv_obj_set_height(bar, 56);
    lv_obj_set_style_bg_color(bar, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(bar, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(bar, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_width(bar, 1, 0);
    lv_obj_set_style_border_side(bar, LV_BORDER_SIDE_BOTTOM, 0);
    lv_obj_set_style_pad_left(bar, 16, 0);
    lv_obj_set_style_pad_right(bar, 16, 0);
    lv_obj_set_style_pad_column(bar, 10, 0);
    lv_obj_set_style_align(bar, LV_ALIGN_CENTER, 0);
    lv_obj_clear_flag(bar, LV_OBJ_FLAG_SCROLLABLE);

    brand_mark(bar);
    th_label(bar, "TheKVM", &lv_font_montserrat_20, TH_HEX_TEXT);

    lv_obj_t *sp = lv_obj_create(bar);
    th_apply_flat(sp);
    lv_obj_set_size(sp, 18, 8);
    lv_obj_clear_flag(sp, LV_OBJ_FLAG_SCROLLABLE);

    for(int i = 0; i < UI_PAGE_COUNT; i++) {
        lv_obj_t *tab = lv_button_create(bar);
        lv_obj_set_size(tab, 124, 40);
        lv_obj_set_style_bg_opa(tab, LV_OPA_TRANSP, 0);
        lv_obj_set_style_border_width(tab, 0, 0);
        lv_obj_set_style_radius(tab, 8, 0);
        lv_obj_set_style_shadow_width(tab, 0, 0);
        lv_obj_set_style_pad_all(tab, 0, 0);
        tab_labels[i] = th_label(tab, tab_texts[i], &lv_font_montserrat_16, TH_HEX_MUTED);
        lv_obj_align(tab_labels[i], LV_ALIGN_CENTER, 0, -2);
        /* Green underline for the active tab */
        lv_obj_t *u = lv_obj_create(tab);
        th_apply_flat(u);
        lv_obj_set_style_bg_color(u, th_color(TH_HEX_GREEN), 0);
        lv_obj_set_style_bg_opa(u, LV_OPA_COVER, 0);
        lv_obj_set_size(u, 64, 3);
        lv_obj_align(u, LV_ALIGN_BOTTOM_MID, 0, -2);
        lv_obj_clear_flag(u, LV_OBJ_FLAG_SCROLLABLE);
        tab_underlines[i] = u;
        tab_btns[i] = tab;
        lv_obj_add_event_cb(tab, tab_clicked, LV_EVENT_CLICKED, (void *)(intptr_t)i);
    }
    th_spacer(bar);
    th_label(bar, "DESIGN C | LVGL", &lv_font_montserrat_14, TH_HEX_FAINT);

    /* ---- Pages host ---------------------------------------------------- */
    lv_obj_t *host = lv_obj_create(root);
    th_apply_flat(host);
    lv_obj_set_width(host, lv_pct(100));
    lv_obj_set_height(host, 0);
    lv_obj_set_flex_grow(host, 1);
    lv_obj_clear_flag(host, LV_OBJ_FLAG_SCROLLABLE);

    pages[UI_PAGE_CONNECT]  = ui_connect_create(host);
    pages[UI_PAGE_DEVICES]  = ui_devices_create(host);
    pages[UI_PAGE_SETTINGS] = ui_settings_create(host);
    pages[UI_PAGE_GUIDE]    = ui_guide_create(host);

    /* ---- Status bar ------------------------------------------------------ */
    lv_obj_t *sbar = lv_obj_create(root);
    th_apply_flat(sbar);
    lv_obj_set_flex_flow(sbar, LV_FLEX_FLOW_ROW);
    lv_obj_set_width(sbar, lv_pct(100));
    lv_obj_set_height(sbar, 30);
    lv_obj_set_style_bg_color(sbar, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(sbar, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(sbar, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_width(sbar, 1, 0);
    lv_obj_set_style_border_side(sbar, LV_BORDER_SIDE_TOP, 0);
    lv_obj_set_style_pad_left(sbar, 16, 0);
    lv_obj_set_style_align(sbar, LV_ALIGN_CENTER, 0);
    lv_obj_clear_flag(sbar, LV_OBJ_FLAG_SCROLLABLE);
    status_lbl = th_label(sbar, "Mock UI | no daemon connected (backend_stub)", &lv_font_montserrat_14, TH_HEX_MUTED);

    /* Pairing overlay lives on the top layer, above everything. */
    ui_pairing_create();

    ui_app_show_page(UI_PAGE_CONNECT);
}
