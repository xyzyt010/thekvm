#include "ui_guide.h"
#include "ui_app.h"
#include "ui_widgets.h"
#include "theme_c.h"
#include "backend_stub.h"
#include <stdio.h>

/* Guide / onboarding: radar page + 5 explainer pages (the Slint guide's
 * six pages, condensed to one body label per page). Screens-only mock:
 * the radar is drawn with plain LVGL shapes (concentric rings, crosshair,
 * blips, a static sweep arm) - no animation loop needed for a mock, and
 * the real daemon sweep can rotate the arm later. */

#define GUIDE_PAGES 6

static const char *guide_titles[GUIDE_PAGES] = {
    "Welcome to TheKVM",
    "Connect in 30 seconds",
    "Both ways, Server or Client",
    "How switching works",
    "Spatial mode: several computers in a grid",
    "Clipboard, lock screens & everyday tips",
};

static const char *guide_bodies[GUIDE_PAGES] = {
    /* 0 welcome (radar above) */
    "One keyboard and mouse for every computer. This computer is scanning your network right now (radar above).\n\n"
    "1. Install TheKVM on the other computer (Windows setup.exe, Linux curl installer, or the Android APK).\n"
    "2. Open TheKVM on both computers. The other computer appears on the radar and under Nearby devices by itself.\n"
    "3. Pick it and press Connect, then compare the six-digit code on BOTH screens | approve only if they match.",
    /* 1 connect */
    "1. Press Scan on the Connect page. Nearby computers appear in the device list.\n\n"
    "2. Pick the computer and press Connect. On the other computer, press Allow when it asks | that approval is the pairing.\n\n"
    "3. Arrange the screens on the Devices page if needed, then push the pointer through the shared edge. Push it back the same way to return.\n\n"
    "Typed IP addresses and pairing codes live behind Manual control in Settings | everyday connecting never needs them.",
    /* 2 roles */
    "The role dropdown (top of the Connect page) decides who may drive whom. Each computer sets its own role:\n\n"
    "Both ways | each computer can drive the other. Push past the shared edge in either direction and control crosses. The everyday choice for two desk computers.\n\n"
    "Server | only THIS computer drives the other. The other stays a screen you reach into; it can never take your pointer.\n\n"
    "Client | only the OTHER computer drives this one. This computer never hands control out; use it on a spare or headless machine.",
    /* 3 edges */
    "Both edges cross | push the pointer past either horizontal edge of this computer and control crosses to the other computer (and back). Pushing off the far edge wraps around to the other screen's far edge, so the two screens behave like a desk that loops. It works the same whether the computers are side by side or not.\n\n"
    "On the Devices page, the lit green/teal bars on each screen show exactly which edges cross.",
    /* 4 spatial */
    "Turn on Multi-node grid (Devices page) and place every computer where it really is | left, right, above, below. The pointer crosses through whichever edge faces that neighbour, exactly like monitors on one desk. Ideal with four computers in a 2 x 2 grid; three in an L-shape works the same way.\n\n"
    "Ctrl+Shift+0 returns control to this computer instantly. Ctrl+Shift+1, 2, 3... jump straight to the 1st, 2nd, 3rd connected computer (This computer is always 0).\n\n"
    "An Android phone can also drive a computer: connect it like any other device and use its trackpad.",
    /* 5 tips */
    "Clipboard | text (and small files) copy and paste between linked computers automatically. Sizes and the switch live in Settings.\n\n"
    "Lock & login screens | the \"Control login, lock and startup screens\" switch in Settings lets a linked computer reach this one even at the login screen. Off by default.\n\n"
    "Stuck feeling? Ctrl+Shift+0 always brings control home. Logs for any problem are in Settings > Advanced > Logs.\n\n"
    "That is everything. Press Start | the screens are already connected the moment both apps are open.",
};

/* Pages 0-1 render as intro + numbered-circle step rows (Slint
 * parity); other pages keep the single body label. */
static const char *guide_intros[2] = {
    "One keyboard and mouse for every computer. This computer is scanning your network right now (radar above).",
    "",
};
static const char *guide_steps[2][3] = {
    {
        "Install TheKVM on the other computer (Windows setup.exe, Linux curl installer, or the Android APK).",
        "Open TheKVM on both computers. The other computer appears on the radar and under Nearby devices by itself.",
        "Pick it and press Connect, then compare the six-digit code on BOTH screens | approve only if they match.",
    },
    {
        "Press Scan on the Connect page. Nearby computers appear in the device list.",
        "Pick the computer and press Connect. On the other computer, press Allow when it asks | that approval is the pairing.",
        "Arrange the screens on the Devices page if needed, then push the pointer through the shared edge. Push it back the same way to return.",
    },
};
static const char *guide_step_foot[2] = {
    "",
    "Typed IP addresses and pairing codes live behind Manual control in Settings | everyday connecting never needs them.",
};

static lv_obj_t *title_lbl;
static lv_obj_t *body_lbl;
static lv_obj_t *indicator_lbl;
static lv_obj_t *steps_box;
static lv_obj_t *step_lbls[3];
static lv_obj_t *steps_foot_lbl;
static lv_obj_t *radar_box;
static lv_obj_t *radar_arm;
static lv_obj_t *radar_b1;
static lv_obj_t *radar_b2;
static int radar_angle; /* tenths of a degree, 0..3599 */
static lv_obj_t *next_btn;
static lv_obj_t *next_btn_lbl;
static lv_obj_t *guide_back_btn;
static int page_index;

static void ring(lv_obj_t *parent, int32_t size, uint32_t border_hex, int32_t border_opa)
{
    lv_obj_t *o = lv_obj_create(parent);
    th_apply_flat(o);
    lv_obj_set_style_bg_opa(o, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_color(o, th_color(border_hex), 0);
    lv_obj_set_style_border_opa(o, (lv_opa_t)border_opa, 0);
    lv_obj_set_style_border_width(o, 1, 0);
    lv_obj_set_style_radius(o, size / 2, 0);
    lv_obj_set_size(o, size, size);
    lv_obj_align(o, LV_ALIGN_CENTER, 0, 0);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
}

static void crosshair(lv_obj_t *parent, int horizontal)
{
    lv_obj_t *o = lv_obj_create(parent);
    th_apply_flat(o);
    lv_obj_set_style_bg_color(o, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_bg_opa(o, 140, 0);
    if(horizontal) lv_obj_set_size(o, 760, 1);
    else           lv_obj_set_size(o, 1, 190);
    lv_obj_align(o, LV_ALIGN_CENTER, 0, 0);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
}

static int blip_flash(int bearing_tenths)
{
    int diff = (radar_angle - bearing_tenths) % 1800;
    if(diff < 0) diff += 1800;
    if(diff > 900) diff = 1800 - diff;
    return diff < 140 ? 255 : 120;
}

static void radar_tick_cb(lv_timer_t *t)
{
    (void)t;
    if(!radar_arm || page_index != 0) return; /* radar lives on page 0 only */
    radar_angle = (radar_angle + 50) % 3600;
    lv_obj_set_style_transform_rotation(radar_arm, radar_angle, 0);
    if(radar_b1) lv_obj_set_style_bg_opa(radar_b1, (lv_opa_t)blip_flash(3410), 0);
    if(radar_b2) lv_obj_set_style_bg_opa(radar_b2, (lv_opa_t)blip_flash(1600), 0);
}

static void build_radar(lv_obj_t *parent)
{
    /* Plain (non-flex) canvas: rings/blips are absolutely aligned to the
     * centre; a flex container would override those alignments. */
    radar_box = lv_obj_create(parent);
    th_apply_card(radar_box);
    lv_obj_set_width(radar_box, lv_pct(100));
    lv_obj_set_height(radar_box, 150);
    lv_obj_set_style_pad_all(radar_box, 0, 0);
    lv_obj_clear_flag(radar_box, LV_OBJ_FLAG_SCROLLABLE);

    crosshair(radar_box, 1);
    crosshair(radar_box, 0);

    ring(radar_box, 146, TH_HEX_GREEN, 90);
    ring(radar_box, 102, TH_HEX_GREEN, 120);
    ring(radar_box, 60, TH_HEX_GREEN, 160);

    /* Sweep arm (animated by radar_tick_cb below), drawn as a thin
     * rotated rectangle through the centre. Rotation unit in LVGL 9
     * style properties is 1/10 degree, pivot centred. */
    lv_obj_t *arm = lv_obj_create(radar_box);
    radar_arm = arm;
    th_apply_flat(arm);
    lv_obj_set_style_bg_color(arm, th_color(TH_HEX_GREEN), 0);
    lv_obj_set_style_bg_opa(arm, LV_OPA_COVER, 0);
    lv_obj_set_size(arm, 138, 2);
    lv_obj_align(arm, LV_ALIGN_CENTER, 0, 0);
    lv_obj_set_style_transform_rotation(arm, 350, 0);
    lv_obj_clear_flag(arm, LV_OBJ_FLAG_SCROLLABLE);

    /* Center dot + labels */
    lv_obj_t *dot = ui_widgets_dot_state(radar_box, 1, 12);
    lv_obj_align(dot, LV_ALIGN_CENTER, 0, 0);
    lv_obj_t *self = th_label(radar_box, backend_stub_self_name(), th_font(14, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    lv_obj_align(self, LV_ALIGN_CENTER, 0, 22);

    /* Blips for the mock nearby computers */
    lv_obj_t *b1 = ui_widgets_dot(radar_box, TH_HEX_GREEN, 10);
    radar_b1 = b1;
    lv_obj_align(b1, LV_ALIGN_CENTER, 104, -36);
    lv_obj_t *l1 = th_label(radar_box, "Studio-PC", th_font(14, TH_FONT_REGULAR), TH_HEX_GREEN);
    lv_obj_align(l1, LV_ALIGN_CENTER, 104, -56);

    lv_obj_t *b2 = ui_widgets_dot(radar_box, TH_HEX_BLUE, 10);
    radar_b2 = b2;
    lv_obj_align(b2, LV_ALIGN_CENTER, -86, 32);
    lv_obj_t *l2 = th_label(radar_box, "Living-room-PC", th_font(14, TH_FONT_REGULAR), TH_HEX_BLUE);
    lv_obj_align(l2, LV_ALIGN_CENTER, -86, 52);

    lv_timer_create(radar_tick_cb, 40, NULL);
}

static void show_guide_page(int idx)
{
    if(idx < 0) idx = 0;
    if(idx >= GUIDE_PAGES) idx = GUIDE_PAGES - 1;
    page_index = idx;
    lv_label_set_text(title_lbl, guide_titles[idx]);
    if(idx < 2) {
        lv_label_set_text(body_lbl, guide_intros[idx]);
        for(int i = 0; i < 3; i++) lv_label_set_text(step_lbls[i], guide_steps[idx][i]);
        lv_label_set_text(steps_foot_lbl, guide_step_foot[idx]);
        lv_obj_clear_flag(steps_box, LV_OBJ_FLAG_HIDDEN);
    } else {
        lv_label_set_text(body_lbl, guide_bodies[idx]);
        lv_obj_add_flag(steps_box, LV_OBJ_FLAG_HIDDEN);
    }
    char ind[32];
    snprintf(ind, sizeof(ind), "%d / %d", idx + 1, GUIDE_PAGES);
    lv_label_set_text(indicator_lbl, ind);
    lv_label_set_text(next_btn_lbl, idx == GUIDE_PAGES - 1 ? "Start using TheKVM" : "Next");
    lv_obj_set_width(next_btn, idx == GUIDE_PAGES - 1 ? 150 : 84);
    if(guide_back_btn) {
        if(idx == 0) lv_obj_add_state(guide_back_btn, LV_STATE_DISABLED);
        else         lv_obj_clear_state(guide_back_btn, LV_STATE_DISABLED);
    }
    if(idx == 0) lv_obj_clear_flag(radar_box, LV_OBJ_FLAG_HIDDEN);
    else         lv_obj_add_flag(radar_box, LV_OBJ_FLAG_HIDDEN);
}

static void back_clicked(lv_event_t *e)
{
    (void)e;
    if(page_index > 0) show_guide_page(page_index - 1);
    else ui_app_set_status("Guide: already on the first page");
}

static void skip_clicked(lv_event_t *e)
{
    (void)e;
    ui_app_guide_back();
    ui_app_set_status("Guide skipped (mock)");
}

static void next_clicked(lv_event_t *e)
{
    (void)e;
    if(page_index >= GUIDE_PAGES - 1) {
        ui_app_guide_back();
        ui_app_set_status("Guide finished (mock)");
    } else {
        show_guide_page(page_index + 1);
    }
}

/* Header chevron: leave the guide entirely (footer Back above only
 * steps one page back). */
static void guide_back_clicked(lv_event_t *e)
{
    (void)e;
    ui_app_guide_back();
}

lv_obj_t *ui_guide_create(lv_obj_t *parent)
{
    lv_obj_t *page = lv_obj_create(parent);
    lv_obj_set_style_bg_opa(page, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(page, 0, 0);
    lv_obj_set_size(page, lv_pct(100), lv_pct(100));
    lv_obj_set_flex_flow(page, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_style_pad_all(page, 16, 0);
    lv_obj_set_style_pad_row(page, 10, 0);
    lv_obj_set_scrollbar_mode(page, LV_SCROLLBAR_MODE_AUTO);

    lv_obj_t *head = th_flat(page);
    lv_obj_set_width(head, lv_pct(100));
    lv_obj_set_height(head, 40);
    lv_obj_set_style_pad_column(head, 12, 0);
    lv_obj_set_flex_align(head, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    /* Back chevron (Slint guide header parity): exits to wherever the
     * guide was opened from (main or Settings). */
    lv_obj_t *head_back = lv_button_create(head);
    lv_obj_set_size(head_back, 36, 36);
    lv_obj_set_style_bg_opa(head_back, LV_OPA_TRANSP, 0);
    lv_obj_set_style_bg_color(head_back, th_color(TH_HEX_HOVER), LV_STATE_HOVERED);
    lv_obj_set_style_border_width(head_back, 0, 0);
    lv_obj_set_style_radius(head_back, 8, 0);
    lv_obj_set_style_shadow_width(head_back, 0, 0);
    lv_obj_set_style_pad_all(head_back, 0, 0);
    lv_obj_clear_flag(head_back, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_t *head_back_lbl = th_label(head_back, "<", th_font(22, TH_FONT_SEMIBOLD), TH_HEX_TEXT);
    lv_obj_align(head_back_lbl, LV_ALIGN_CENTER, 0, -1);
    lv_obj_add_event_cb(head_back, guide_back_clicked, LV_EVENT_CLICKED, NULL);
    th_label(head, "Guide", th_font(25, TH_FONT_XBOLD), TH_HEX_TEXT);
    th_spacer(head);
    indicator_lbl = th_label(head, "1 / 6", th_font(15, TH_FONT_SEMIBOLD), TH_HEX_MUTED);

    build_radar(page);

    title_lbl = th_label(page, guide_titles[0], th_font(27, TH_FONT_XBOLD), TH_HEX_TEXT);
    lv_obj_set_width(title_lbl, lv_pct(100));

    body_lbl = th_label(page, guide_bodies[0], th_font(15, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    lv_obj_set_width(body_lbl, lv_pct(100));
    lv_label_set_long_mode(body_lbl, LV_LABEL_LONG_WRAP);

    /* Numbered step rows (pages 0-1): 30px accent-panel circles with
     * 16/800 numbers + 15px step text. */
    steps_box = th_flat(page);
    lv_obj_set_flex_flow(steps_box, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(steps_box, lv_pct(100));
    lv_obj_set_height(steps_box, 210); /* explicit: flex auto-height clips wrapped rows */
    lv_obj_set_style_pad_row(steps_box, 10, 0);
    lv_obj_clear_flag(steps_box, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(steps_box, LV_OBJ_FLAG_HIDDEN);
    for(int i = 0; i < 3; i++) {
        lv_obj_t *srow = th_flat(steps_box);
        lv_obj_set_width(srow, lv_pct(100));
        lv_obj_set_height(srow, 46);
        lv_obj_set_style_pad_column(srow, 12, 0);
        lv_obj_set_flex_align(srow, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        lv_obj_clear_flag(srow, LV_OBJ_FLAG_SCROLLABLE);
        lv_obj_t *circle = lv_obj_create(srow);
        th_apply_flat(circle);
        lv_obj_set_style_bg_color(circle, th_color(TH_HEX_ACCENT_PANEL), 0);
        lv_obj_set_style_bg_opa(circle, LV_OPA_COVER, 0);
        lv_obj_set_style_border_color(circle, th_color(TH_HEX_ACCENT_BORDER), 0);
        lv_obj_set_style_border_width(circle, 1, 0);
        lv_obj_set_style_radius(circle, 15, 0);
        lv_obj_set_size(circle, 30, 30);
        lv_obj_clear_flag(circle, LV_OBJ_FLAG_SCROLLABLE);
        char numbuf[4];
        snprintf(numbuf, sizeof(numbuf), "%d", i + 1);
        lv_obj_t *num = th_label(circle, numbuf, th_font(16, TH_FONT_XBOLD), TH_HEX_ACCENT_TEXT);
        lv_obj_align(num, LV_ALIGN_CENTER, 0, 0);
        step_lbls[i] = th_label(srow, "", th_font(15, TH_FONT_REGULAR), TH_HEX_TEXT_2);
        lv_obj_set_flex_grow(step_lbls[i], 1);
        lv_label_set_long_mode(step_lbls[i], LV_LABEL_LONG_WRAP);
    }
    steps_foot_lbl = th_label(steps_box, "", th_font(15, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    lv_obj_set_width(steps_foot_lbl, lv_pct(100));
    lv_label_set_long_mode(steps_foot_lbl, LV_LABEL_LONG_WRAP);

    /* Nav row pinned after content (page scrolls if needed). Thin spacer:
     * the stock 8px-minimum spacer pushed the nav below the fold. */
    lv_obj_t *nav_spacer = lv_obj_create(page);
    th_apply_flat(nav_spacer);
    lv_obj_set_width(nav_spacer, lv_pct(100));
    lv_obj_set_height(nav_spacer, 2);
    lv_obj_set_flex_grow(nav_spacer, 1);
    lv_obj_clear_flag(nav_spacer, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_t *nav = th_flat(page);
    lv_obj_set_width(nav, lv_pct(100));
    lv_obj_set_style_pad_column(nav, 12, 0);
    lv_obj_t *back = th_button(nav, "Back", TH_BTN_SECONDARY, 84, 36);
    lv_obj_add_event_cb(back, back_clicked, LV_EVENT_CLICKED, NULL);
    guide_back_btn = back;
    th_spacer(nav);
    lv_obj_t *skip = th_button(nav, "Skip tour", TH_BTN_SECONDARY, 92, 36);
    lv_obj_add_event_cb(skip, skip_clicked, LV_EVENT_CLICKED, NULL);
    next_btn = th_button(nav, "Next", TH_BTN_PRIMARY, 84, 36);
    next_btn_lbl = lv_obj_get_child(next_btn, 0);
    lv_obj_add_event_cb(next_btn, next_clicked, LV_EVENT_CLICKED, NULL);

    show_guide_page(0);
    return page;
}
