#include "ui_guide.h"
#include "ui_app.h"
#include "ui_widgets.h"
#include "theme_c.h"
#include "backend_stub.h"
#include <stdio.h>
#include <math.h>

/* Guide / onboarding: radar page + 5 explainer pages (the Slint guide's
 * six pages, condensed to one body label per page). Screens-only mock:
 * the radar matches Slint's expanding scan rings (3 rings growing
 * 36->240px over a 36-tick cycle, fading as they expand) with pulsing
 * blips; pages 3-4 carry the MonitorCard diagrams (edges pair +
 * spatial 2x2 grid with arrows and disabled axis toggles). */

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
static lv_obj_t *radar_rings[3];
static lv_obj_t *radar_cross_h, *radar_cross_v;
static lv_obj_t *radar_glyph, *radar_self_lbl;
static lv_obj_t *radar_b1, *radar_b2, *radar_l1, *radar_l2;
static int radar_tick_count;
static lv_obj_t *diag_edges, *diag_spatial;
static lv_obj_t *next_btn;
static lv_obj_t *next_btn_lbl;
static lv_obj_t *guide_back_btn;
static int page_index;

/* Diagram arrow segments (accent, 2px) from a small static pool. */
static lv_point_precise_t guide_pool[128][2];
static int guide_pool_n;

static void guide_seg(lv_obj_t *parent, int32_t x1, int32_t y1, int32_t x2, int32_t y2)
{
    lv_point_precise_t *s = guide_pool[guide_pool_n++];
    s[0].x = x1; s[0].y = y1;
    s[1].x = x2; s[1].y = y2;
    lv_obj_t *o = lv_line_create(parent);
    lv_line_set_points(o, s, 2);
    lv_obj_set_style_line_color(o, th_color(TH_HEX_ACCENT), LV_PART_MAIN);
    lv_obj_set_style_line_width(o, 2, LV_PART_MAIN);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_pos(o, 0, 0);
    int32_t mx = x1 > x2 ? x1 : x2;
    int32_t my = y1 > y2 ? y1 : y2;
    lv_obj_set_size(o, mx + 2, my + 2);
}

static void radar_tick_cb(lv_timer_t *t)
{
    (void)t;
    if(!radar_box || page_index != 0) return; /* radar lives on page 0 only */
    radar_tick_count++;
    /* Expanding scan rings: 36->240px over a 36-tick (90ms) cycle,
     * fade 0.55*(1-off), phase-offset by thirds (Slint recipe). */
    for(int i = 0; i < 3; i++) {
        float off = (float)((radar_tick_count + i * 12) % 36) / 36.0f;
        int32_t sz = (int32_t)(36 + 204 * off);
        lv_obj_t *r = radar_rings[i];
        if(!r) continue;
        lv_obj_set_size(r, sz, sz);
        lv_obj_set_style_radius(r, sz / 2, 0);
        lv_obj_set_style_border_opa(r, (lv_opa_t)(140 * (1.0f - off)), 0);
        lv_obj_align(r, LV_ALIGN_CENTER, 0, 0);
    }
    /* Blips pulse 0.55 + 0.45*sin(tick*0.7deg [+114deg for blip 2]). */
    float s1 = sinf((float)radar_tick_count * 0.7f * 0.0174533f);
    float s2 = sinf(((float)radar_tick_count * 0.7f + 114.0f) * 0.0174533f);
    if(radar_b1) lv_obj_set_style_bg_opa(radar_b1, (lv_opa_t)((0.55f + 0.45f * s1) * 255), 0);
    if(radar_b2) lv_obj_set_style_bg_opa(radar_b2, (lv_opa_t)((0.55f + 0.45f * s2) * 255), 0);
}

static void radar_layout(void)
{
    if(!radar_box) return;
    int32_t W = lv_obj_get_width(radar_box);
    int32_t H = lv_obj_get_height(radar_box);
    if(W <= 0 || H <= 0) return;
    if(radar_cross_h) lv_obj_set_size(radar_cross_h, W - 24, 1);
    if(radar_cross_v) lv_obj_set_size(radar_cross_v, 1, H - 24);
    if(radar_glyph) lv_obj_set_pos(radar_glyph, (W - 88) / 2, (H - 60) / 2 - 12);
    if(radar_b1) lv_obj_set_pos(radar_b1, (int32_t)(W * 0.72f) - 7, (int32_t)(H * 0.24f) - 7);
    if(radar_b2) lv_obj_set_pos(radar_b2, (int32_t)(W * 0.22f) - 7, (int32_t)(H * 0.64f) - 7);
    if(radar_l1) lv_obj_set_pos(radar_l1, (int32_t)(W * 0.72f) + 11, (int32_t)(H * 0.24f) - 8);
    if(radar_l2) lv_obj_set_pos(radar_l2, (int32_t)(W * 0.22f) + 11, (int32_t)(H * 0.64f) - 8);
}

static void radar_size_cb(lv_event_t *e)
{
    (void)e;
    radar_layout();
}

static void build_radar(lv_obj_t *parent)
{
    /* Plain (non-flex) canvas: rings/blips are absolutely positioned;
     * a flex container would override those placements. */
    radar_box = lv_obj_create(parent);
    th_apply_card(radar_box);
    lv_obj_set_width(radar_box, lv_pct(100));
    lv_obj_set_height(radar_box, 252);
    lv_obj_set_style_radius(radar_box, 14, 0);
    lv_obj_set_style_pad_all(radar_box, 0, 0);
    lv_obj_clear_flag(radar_box, LV_OBJ_FLAG_SCROLLABLE);

    /* Crosshair through the centre, inset 12px, 60% border. */
    radar_cross_h = lv_obj_create(radar_box);
    th_apply_flat(radar_cross_h);
    lv_obj_set_style_bg_color(radar_cross_h, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_bg_opa(radar_cross_h, 153, 0);
    lv_obj_set_size(radar_cross_h, 760, 1);
    lv_obj_align(radar_cross_h, LV_ALIGN_CENTER, 0, 0);
    lv_obj_clear_flag(radar_cross_h, LV_OBJ_FLAG_SCROLLABLE);
    radar_cross_v = lv_obj_create(radar_box);
    th_apply_flat(radar_cross_v);
    lv_obj_set_style_bg_color(radar_cross_v, th_color(TH_HEX_BORDER), 0);
    lv_obj_set_style_bg_opa(radar_cross_v, 153, 0);
    lv_obj_set_size(radar_cross_v, 1, 228);
    lv_obj_align(radar_cross_v, LV_ALIGN_CENTER, 0, 0);
    lv_obj_clear_flag(radar_cross_v, LV_OBJ_FLAG_SCROLLABLE);

    /* Expanding scan rings (animated in radar_tick_cb). */
    for(int i = 0; i < 3; i++) {
        lv_obj_t *r = lv_obj_create(radar_box);
        th_apply_flat(r);
        lv_obj_set_style_bg_opa(r, LV_OPA_TRANSP, 0);
        lv_obj_set_style_border_color(r, th_color(TH_HEX_ACCENT), 0);
        lv_obj_set_style_border_width(r, 2, 0);
        lv_obj_set_style_radius(r, 18, 0);
        lv_obj_set_size(r, 36, 36);
        lv_obj_align(r, LV_ALIGN_CENTER, 0, 0);
        lv_obj_clear_flag(r, LV_OBJ_FLAG_SCROLLABLE);
        radar_rings[i] = r;
    }

    /* Discovered-computer blips (pulsing) + name labels. */
    radar_b1 = ui_widgets_dot(radar_box, TH_HEX_GREEN, 14);
    radar_l1 = th_label(radar_box, "Studio-PC", th_font(14, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    radar_b2 = ui_widgets_dot(radar_box, TH_HEX_GREEN, 14);
    radar_l2 = th_label(radar_box, "Living-room-PC", th_font(14, TH_FONT_REGULAR), TH_HEX_TEXT_2);

    /* This computer at the centre: 88x60 accent-panel glyph with a
     * screen outline and presence dot (Slint radar-canvas centre). */
    radar_glyph = lv_obj_create(radar_box);
    th_apply_flat(radar_glyph);
    lv_obj_set_style_bg_color(radar_glyph, th_color(TH_HEX_ACCENT_PANEL), 0);
    lv_obj_set_style_bg_opa(radar_glyph, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(radar_glyph, th_color(TH_HEX_ACCENT), 0);
    lv_obj_set_style_border_width(radar_glyph, 2, 0);
    lv_obj_set_style_radius(radar_glyph, 10, 0);
    lv_obj_set_size(radar_glyph, 88, 60);
    lv_obj_clear_flag(radar_glyph, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_t *gscreen = lv_obj_create(radar_glyph);
    th_apply_flat(gscreen);
    lv_obj_set_style_bg_opa(gscreen, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_color(gscreen, th_color(TH_HEX_ACCENT), 0);
    lv_obj_set_style_border_width(gscreen, 2, 0);
    lv_obj_set_style_radius(gscreen, 4, 0);
    lv_obj_set_size(gscreen, 36, 24);
    lv_obj_set_pos(gscreen, 26, 12);
    lv_obj_clear_flag(gscreen, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_t *gdot = lv_obj_create(radar_glyph);
    th_apply_flat(gdot);
    lv_obj_set_style_bg_color(gdot, th_color(TH_HEX_ACCENT), 0);
    lv_obj_set_style_bg_opa(gdot, LV_OPA_COVER, 0);
    lv_obj_set_style_radius(gdot, 5, 0);
    lv_obj_set_size(gdot, 10, 10);
    lv_obj_set_pos(gdot, 39, 41);
    lv_obj_clear_flag(gdot, LV_OBJ_FLAG_SCROLLABLE);

    radar_self_lbl = th_label(radar_box, backend_stub_self_name(),
                              th_font(14, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    lv_obj_align(radar_self_lbl, LV_ALIGN_CENTER, 0, 52);

    lv_obj_add_event_cb(radar_box, radar_size_cb, LV_EVENT_SIZE_CHANGED, NULL);
    lv_obj_update_layout(radar_box);
    radar_layout();
    lv_timer_create(radar_tick_cb, 90, NULL);
}

/* --- MonitorCard diagrams (pages 3-4) ---------------------------------- */

static lv_obj_t *arrow_slot(lv_obj_t *parent, int32_t w, int32_t h)
{
    lv_obj_t *o = lv_obj_create(parent);
    th_apply_flat(o);
    lv_obj_set_size(o, w, h);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(o, LV_OBJ_FLAG_CLICKABLE);
    return o;
}

static void h_arrow(lv_obj_t *slot, int double_headed)
{
    /* 36x118 slot; arrow centred at y=59 (Slint (2,52)+(2..30,7)). */
    guide_seg(slot, 2, 59, 28, 59);
    guide_seg(slot, 28, 59, 21, 53);
    guide_seg(slot, 28, 59, 21, 65);
    if(double_headed) {
        guide_seg(slot, 30, 59, 4, 59);
        guide_seg(slot, 4, 59, 11, 53);
        guide_seg(slot, 4, 59, 11, 65);
    }
}

static void v_arrow(lv_obj_t *slot)
{
    /* 160x24 slot; double vertical arrow at x=80 (Slint (66,2)+(14,2..18)). */
    guide_seg(slot, 80, 4, 80, 20);
    guide_seg(slot, 80, 20, 74, 14);
    guide_seg(slot, 80, 20, 86, 14);
    guide_seg(slot, 80, 4, 74, 10);
    guide_seg(slot, 80, 4, 86, 10);
}

static void guide_toggle_noop(void *ud, const char *label, int checked)
{
    (void)ud; (void)label; (void)checked;
}

static void diagram_row(lv_obj_t *parent, int32_t h, int32_t col_pad)
{
    lv_obj_set_width(parent, lv_pct(100));
    lv_obj_set_height(parent, h);
    lv_obj_set_style_pad_column(parent, col_pad, 0);
    lv_obj_set_flex_align(parent, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    lv_obj_clear_flag(parent, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(parent, LV_OBJ_FLAG_CLICKABLE);
}

static void build_diagrams(lv_obj_t *parent)
{
    /* Page 3 (edges): THIS PC (exit both sides) -> LINKED (enter both). */
    diag_edges = th_flat(parent);
    lv_obj_set_flex_flow(diag_edges, LV_FLEX_FLOW_ROW);
    diagram_row(diag_edges, 118, 26);
    lv_obj_add_flag(diag_edges, LV_OBJ_FLAG_HIDDEN);
    {
        ui_monitor_opts_t o1 = { 1, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, NULL };
        ui_widgets_monitor_tile(diag_edges, "Left screen", &o1);
        lv_obj_t *slot = arrow_slot(diag_edges, 36, 118);
        h_arrow(slot, 0);
        ui_monitor_opts_t o2 = { 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, NULL };
        ui_widgets_monitor_tile(diag_edges, "Right screen", &o2);
    }

    /* Page 4 (spatial): 2x2 grid, THIS PC bottom-left. */
    diag_spatial = lv_obj_create(parent);
    th_apply_flat(diag_spatial);
    lv_obj_set_flex_flow(diag_spatial, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(diag_spatial, lv_pct(100));
    lv_obj_set_height(diag_spatial, LV_SIZE_CONTENT);
    lv_obj_set_style_pad_all(diag_spatial, 0, 0);
    lv_obj_set_style_pad_row(diag_spatial, 10, 0);
    lv_obj_clear_flag(diag_spatial, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_clear_flag(diag_spatial, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_flag(diag_spatial, LV_OBJ_FLAG_HIDDEN);
    {
        ui_monitor_opts_t t1 = { 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, "1 | TOP-LEFT" };
        ui_monitor_opts_t t2 = { 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, "2 | TOP-RIGHT" };
        ui_monitor_opts_t t3 = { 1, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0, "3 | THIS PC" };
        ui_monitor_opts_t t4 = { 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1, "4 | BOTTOM-RIGHT" };

        lv_obj_t *r1 = th_flat(diag_spatial);
        lv_obj_set_flex_flow(r1, LV_FLEX_FLOW_ROW);
        diagram_row(r1, 118, 10);
        ui_widgets_monitor_tile(r1, "Computer 1", &t1);
        h_arrow(arrow_slot(r1, 36, 118), 1);
        ui_widgets_monitor_tile(r1, "Computer 2", &t2);

        lv_obj_t *r2 = th_flat(diag_spatial);
        lv_obj_set_flex_flow(r2, LV_FLEX_FLOW_ROW);
        diagram_row(r2, 24, 10);
        v_arrow(arrow_slot(r2, 160, 24));
        arrow_slot(r2, 36, 24);
        v_arrow(arrow_slot(r2, 160, 24));

        lv_obj_t *r3 = th_flat(diag_spatial);
        lv_obj_set_flex_flow(r3, LV_FLEX_FLOW_ROW);
        diagram_row(r3, 118, 10);
        ui_widgets_monitor_tile(r3, "Your computer", &t3);
        h_arrow(arrow_slot(r3, 36, 118), 1);
        ui_widgets_monitor_tile(r3, "Computer 4", &t4);

        /* Axis toggles as they sit in Settings > Devices (disabled). */
        const char *labels[3] = {
            "Horizontal edges (left / right)",
            "Vertical edges (top / bottom)",
            "Wrap around outer edges",
        };
        for(int i = 0; i < 3; i++) {
            lv_obj_t *row = ui_widgets_toggle_row(diag_spatial, labels[i], 1,
                                                  guide_toggle_noop, NULL);
            lv_obj_t *sw = lv_obj_get_child(row, 1);
            if(sw) lv_obj_add_state(sw, LV_STATE_DISABLED);
        }
    }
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
    if(diag_edges) {
        if(idx == 3) lv_obj_clear_flag(diag_edges, LV_OBJ_FLAG_HIDDEN);
        else         lv_obj_add_flag(diag_edges, LV_OBJ_FLAG_HIDDEN);
    }
    if(diag_spatial) {
        if(idx == 4) lv_obj_clear_flag(diag_spatial, LV_OBJ_FLAG_HIDDEN);
        else         lv_obj_add_flag(diag_spatial, LV_OBJ_FLAG_HIDDEN);
    }
}

void ui_guide_show_page(int idx)
{
    show_guide_page(idx);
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

    build_diagrams(page);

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
