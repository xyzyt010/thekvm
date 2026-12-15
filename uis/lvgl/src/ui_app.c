#include "ui_app.h"
#include "ui_connect.h"
#include "ui_devices.h"
#include "ui_settings.h"
#include "ui_guide.h"
#include "ui_pairing.h"
#include "theme_c.h"

/* App shell (DESIGN C): mirrors production Slint navigation exactly.
 * Main view: 52px header ("TheKVM" 27/800 + gear Settings 126x38).
 * Settings view: back chevron + "Settings" 26/800 + 264x36 segmented
 * Devices|General pill. Guide view: own header with back chevron.
 * Status: transient 28px notice strip, 7 s auto-hide (Slint parity). */

static lv_obj_t *header_bar;
static lv_obj_t *notice_bar;
static lv_obj_t *notice_lbl;
static lv_timer_t *notice_timer;
static lv_obj_t *connect_page;
static lv_obj_t *settings_view;
static lv_obj_t *devices_page;
static lv_obj_t *settings_page;
static lv_obj_t *guide_page;
static lv_obj_t *seg_btns[2];
static lv_obj_t *seg_labels[2];
static int current_page = UI_PAGE_CONNECT;
static int guide_back_target = UI_PAGE_CONNECT;

static void notice_hide_cb(lv_timer_t *t)
{
    (void)t;
    if(notice_bar) lv_obj_add_flag(notice_bar, LV_OBJ_FLAG_HIDDEN);
}

static void select_segment(int devices)
{
    /* Segmented pill: selected = accent-panel fill + accent text. */
    for(int i = 0; i < 2; i++) {
        int selected = (i == 0 && devices) || (i == 1 && !devices);
        lv_obj_set_style_bg_color(seg_btns[i],
                                  th_color(selected ? TH_HEX_ACCENT_PANEL : TH_HEX_PANEL), 0);
        lv_obj_set_style_bg_opa(seg_btns[i], selected ? LV_OPA_COVER : LV_OPA_TRANSP, 0);
        lv_obj_set_style_text_color(seg_labels[i],
                                    th_color(selected ? TH_HEX_ACCENT_TEXT : TH_HEX_MUTED), 0);
    }
    if(devices) {
        lv_obj_clear_flag(devices_page, LV_OBJ_FLAG_HIDDEN);
        lv_obj_add_flag(settings_page, LV_OBJ_FLAG_HIDDEN);
    } else {
        lv_obj_add_flag(devices_page, LV_OBJ_FLAG_HIDDEN);
        lv_obj_clear_flag(settings_page, LV_OBJ_FLAG_HIDDEN);
    }
}

static void seg_clicked(lv_event_t *e)
{
    int idx = (int)(intptr_t)lv_event_get_user_data(e);
    select_segment(idx == 0);
    current_page = idx == 0 ? UI_PAGE_DEVICES : UI_PAGE_SETTINGS;
}

static void gear_clicked(lv_event_t *e)
{
    (void)e;
    ui_app_show_page(UI_PAGE_SETTINGS);
}

static void back_clicked(lv_event_t *e)
{
    (void)e;
    ui_app_show_page(UI_PAGE_CONNECT);
}

void ui_app_show_page(int page_index)
{
    if(page_index < 0 || page_index >= UI_PAGE_COUNT) return;
    current_page = page_index;
    int settings = (page_index == UI_PAGE_SETTINGS || page_index == UI_PAGE_DEVICES);
    int guide = (page_index == UI_PAGE_GUIDE);

    if(page_index == UI_PAGE_CONNECT) lv_obj_clear_flag(header_bar, LV_OBJ_FLAG_HIDDEN);
    else                               lv_obj_add_flag(header_bar, LV_OBJ_FLAG_HIDDEN);

    if(page_index == UI_PAGE_CONNECT) lv_obj_clear_flag(connect_page, LV_OBJ_FLAG_HIDDEN);
    else                               lv_obj_add_flag(connect_page, LV_OBJ_FLAG_HIDDEN);

    if(settings) lv_obj_clear_flag(settings_view, LV_OBJ_FLAG_HIDDEN);
    else         lv_obj_add_flag(settings_view, LV_OBJ_FLAG_HIDDEN);
    if(settings) select_segment(page_index == UI_PAGE_DEVICES);

    if(guide) lv_obj_clear_flag(guide_page, LV_OBJ_FLAG_HIDDEN);
    else      lv_obj_add_flag(guide_page, LV_OBJ_FLAG_HIDDEN);
}

void ui_app_open_guide(int from_settings)
{
    guide_back_target = from_settings ? UI_PAGE_SETTINGS : UI_PAGE_CONNECT;
    ui_app_show_page(UI_PAGE_GUIDE);
}

void ui_app_guide_back(void)
{
    ui_app_show_page(guide_back_target);
}

int ui_app_current_page(void) { return current_page; }

void ui_app_set_status(const char *text)
{
    if(!notice_lbl || !text) return;
    lv_label_set_text(notice_lbl, text);
    lv_obj_clear_flag(notice_bar, LV_OBJ_FLAG_HIDDEN);
    if(notice_timer) lv_timer_resume(notice_timer);
    if(notice_timer) lv_timer_reset(notice_timer);
}

/* Flat header button (gear/back): transparent, hover fill, centred label. */
static lv_obj_t *header_button(lv_obj_t *parent, int32_t w, int32_t h,
                               lv_event_cb_t cb)
{
    lv_obj_t *b = lv_button_create(parent);
    lv_obj_set_size(b, w, h);
    lv_obj_set_style_bg_opa(b, LV_OPA_TRANSP, 0);
    lv_obj_set_style_bg_color(b, th_color(TH_HEX_HOVER), LV_STATE_HOVERED);
    lv_obj_set_style_border_width(b, 0, 0);
    lv_obj_set_style_radius(b, 9, 0);
    lv_obj_set_style_shadow_width(b, 0, 0);
    lv_obj_set_style_pad_all(b, 0, 0);
    lv_obj_set_flex_flow(b, LV_FLEX_FLOW_ROW);
    lv_obj_set_flex_align(b, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_set_style_pad_column(b, 7, 0);
    lv_obj_clear_flag(b, LV_OBJ_FLAG_SCROLLABLE);
    if(cb) lv_obj_add_event_cb(b, cb, LV_EVENT_CLICKED, NULL);
    return b;
}

void ui_app_build(void)
{
    lv_obj_t *scr = lv_screen_active();
    lv_obj_set_style_bg_color(scr, th_color(TH_HEX_BG), 0);
    lv_obj_set_style_bg_opa(scr, LV_OPA_COVER, 0);
    lv_obj_set_style_pad_all(scr, 0, 0);
    lv_obj_set_style_border_width(scr, 0, 0);

    /* Root column: header / notice / views */
    lv_obj_t *root = lv_obj_create(scr);
    th_apply_flat(root);
    lv_obj_set_size(root, lv_pct(100), lv_pct(100));
    lv_obj_set_flex_flow(root, LV_FLEX_FLOW_COLUMN);
    lv_obj_clear_flag(root, LV_OBJ_FLAG_SCROLLABLE);

    /* ---- Main header (52px: title + gear Settings) -------------------- */
    header_bar = lv_obj_create(root);
    th_apply_flat(header_bar);
    lv_obj_set_flex_flow(header_bar, LV_FLEX_FLOW_ROW);
    lv_obj_set_width(header_bar, lv_pct(100));
    lv_obj_set_height(header_bar, 52);
    lv_obj_set_style_pad_left(header_bar, 12, 0);
    lv_obj_set_style_pad_right(header_bar, 12, 0);
    lv_obj_set_flex_align(header_bar, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_clear_flag(header_bar, LV_OBJ_FLAG_SCROLLABLE);

    th_label(header_bar, "TheKVM", th_font(27, TH_FONT_XBOLD), TH_HEX_TEXT);
    th_spacer(header_bar);

    /* Text label only: the gear glyph is absent from both Segoe UI and
     * Segoe UI Symbol builds we tried (tofu box) — a clean centred
     * "Settings" reads better than a broken icon. */
    lv_obj_t *gear = header_button(header_bar, 104, 38, gear_clicked);
    th_label(gear, "Settings", th_font(16, TH_FONT_SEMIBOLD), TH_HEX_TEXT);

    /* ---- Transient notice strip (hidden unless set_status) ------------ */
    notice_bar = lv_obj_create(root);
    th_apply_flat(notice_bar);
    lv_obj_set_flex_flow(notice_bar, LV_FLEX_FLOW_ROW);
    lv_obj_set_width(notice_bar, lv_pct(100));
    lv_obj_set_height(notice_bar, 28);
    lv_obj_set_style_bg_color(notice_bar, th_color(TH_HEX_PANEL_RAISED), 0);
    lv_obj_set_style_bg_opa(notice_bar, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(notice_bar, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_border_width(notice_bar, 1, 0);
    lv_obj_set_style_border_side(notice_bar, LV_BORDER_SIDE_BOTTOM, 0);
    lv_obj_set_style_pad_left(notice_bar, 12, 0);
    lv_obj_set_flex_align(notice_bar, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_clear_flag(notice_bar, LV_OBJ_FLAG_SCROLLABLE);
    notice_lbl = th_label(notice_bar, "", th_font(15, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    lv_obj_add_flag(notice_bar, LV_OBJ_FLAG_HIDDEN);
    notice_timer = lv_timer_create(notice_hide_cb, 7000, NULL);
    lv_timer_pause(notice_timer);

    /* ---- Views host ----------------------------------------------------- */
    lv_obj_t *host = lv_obj_create(root);
    th_apply_flat(host);
    lv_obj_set_width(host, lv_pct(100));
    lv_obj_set_height(host, 0);
    lv_obj_set_flex_grow(host, 1);
    lv_obj_clear_flag(host, LV_OBJ_FLAG_SCROLLABLE);

    connect_page = ui_connect_create(host);

    /* Settings view: back header + segmented pill + content slots. */
    settings_view = lv_obj_create(host);
    th_apply_flat(settings_view);
    lv_obj_set_size(settings_view, lv_pct(100), lv_pct(100));
    lv_obj_set_flex_flow(settings_view, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_style_pad_all(settings_view, 12, 0);
    lv_obj_set_style_pad_row(settings_view, 10, 0);
    lv_obj_clear_flag(settings_view, LV_OBJ_FLAG_SCROLLABLE);

    lv_obj_t *shead = th_flat(settings_view);
    lv_obj_set_width(shead, lv_pct(100));
    lv_obj_set_height(shead, 44);
    lv_obj_set_style_pad_column(shead, 12, 0);
    lv_obj_set_flex_align(shead, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_clear_flag(shead, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_t *back = header_button(shead, 36, 36, back_clicked);
    th_label(back, "<", th_font(22, TH_FONT_SEMIBOLD), TH_HEX_TEXT); /* chevron (symbol fonts lack U+2039 here) */
    th_label(shead, "Settings", th_font(26, TH_FONT_XBOLD), TH_HEX_TEXT);

    /* Segmented pill 264x36 (Devices | General), centred. */
    lv_obj_t *seg_row = th_flat(settings_view);
    lv_obj_set_width(seg_row, lv_pct(100));
    lv_obj_set_height(seg_row, 36);
    lv_obj_set_flex_align(seg_row, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_clear_flag(seg_row, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_t *pill = lv_obj_create(seg_row);
    th_apply_flat(pill);
    lv_obj_set_flex_flow(pill, LV_FLEX_FLOW_ROW);
    lv_obj_set_size(pill, 264, 36);
    lv_obj_set_style_bg_color(pill, th_color(TH_HEX_PANEL), 0);
    lv_obj_set_style_bg_opa(pill, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(pill, th_color(TH_HEX_BORDER_STRONG), 0);
    lv_obj_set_style_border_width(pill, 1, 0);
    lv_obj_set_style_radius(pill, 18, 0);
    lv_obj_set_style_pad_all(pill, 2, 0);
    lv_obj_set_style_pad_column(pill, 2, 0);
    lv_obj_clear_flag(pill, LV_OBJ_FLAG_SCROLLABLE);
    const char *seg_texts[2] = { "Devices", "General" };
    for(int i = 0; i < 2; i++) {
        lv_obj_t *b = lv_button_create(pill);
        lv_obj_set_size(b, 130, 32);
        lv_obj_set_style_border_width(b, 0, 0);
        lv_obj_set_style_radius(b, 16, 0);
        lv_obj_set_style_shadow_width(b, 0, 0);
        lv_obj_set_style_pad_all(b, 0, 0);
        lv_obj_clear_flag(b, LV_OBJ_FLAG_SCROLLABLE);
        seg_labels[i] = th_label(b, seg_texts[i], th_font(15, TH_FONT_BOLD), TH_HEX_MUTED);
        lv_obj_align(seg_labels[i], LV_ALIGN_CENTER, 0, 0);
        seg_btns[i] = b;
        lv_obj_add_event_cb(b, seg_clicked, LV_EVENT_CLICKED, (void *)(intptr_t)i);
    }

    /* Content slots: pages are 100%x100% roots; host is non-flex so they
     * overlap exactly and visibility picks the active segment. */
    lv_obj_t *content = lv_obj_create(settings_view);
    th_apply_flat(content);
    lv_obj_set_width(content, lv_pct(100));
    lv_obj_set_height(content, 0);
    lv_obj_set_flex_grow(content, 1);
    lv_obj_clear_flag(content, LV_OBJ_FLAG_SCROLLABLE);

    devices_page = ui_devices_create(content);
    settings_page = ui_settings_create(content);

    guide_page = ui_guide_create(host);

    /* Pairing overlay lives on the top layer, above everything. */
    ui_pairing_create();

    ui_app_show_page(UI_PAGE_CONNECT);
}
