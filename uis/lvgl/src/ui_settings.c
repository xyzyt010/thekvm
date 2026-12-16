#include "ui_settings.h"
#include "ui_app.h"
#include "ui_connect.h"
#include "ui_widgets.h"
#include "theme_c.h"
#include "backend_stub.h"
#include <stdio.h>

/* Settings page: This computer + General toggles + Allowed connections
 * + Advanced. backend_stub seam: toggles/names/logs are mock state;
 * the real app persists these through the daemon config callbacks
 * (apply-config / apply-hotkey-switch / apply-auto-discover / ...). */

static lv_obj_t *name_ta;
static lv_obj_t *logs_box;

static void toggle_changed(void *user_data, const char *label, int checked)
{
    (void)user_data;
    char buf[192];
    snprintf(buf, sizeof(buf), "%s: %s (mock | no daemon yet)", label, checked ? "on" : "off");
    ui_app_set_status(buf);
}

/* Speed slider: echo the step into its value label (mock; the real
 * app writes the per-peer speed through the daemon control plane). */
static void speed_slider_changed(lv_event_t *e)
{
    lv_obj_t *slider = lv_event_get_target(e);
    lv_obj_t *val = (lv_obj_t *)lv_event_get_user_data(e);
    char buf[8];
    snprintf(buf, sizeof(buf), "%d", (int)lv_slider_get_value(slider));
    lv_label_set_text(val, buf);
}

static void save_name_clicked(lv_event_t *e)
{
    (void)e;
    const char *name = lv_textarea_get_text(name_ta);
    ui_connect_set_self_name(name && name[0] ? name : backend_stub_self_name());
    ui_app_set_status("Computer name saved (mock)");
}

static void save_clip_clicked(lv_event_t *e)
{
    (void)e;
    ui_app_set_status("Clipboard limit saved (mock)");
}

static void layout_changed(lv_event_t *e)
{
    lv_obj_t *dd = lv_event_get_target(e);
    char sel[48];
    lv_dropdown_get_selected_str(dd, sel, sizeof(sel));
    char buf[128];
    snprintf(buf, sizeof(buf), "Nearby devices layout: %s (mock)", sel);
    ui_app_set_status(buf);
}

static void logs_clicked(lv_event_t *e)
{
    (void)e;
    /* Mock log tail; the real backend tails the daemon log file. */
    if(lv_obj_get_child_cnt(logs_box) == 0) {
        th_label(logs_box, "[mock] thekvm daemon ready (would tail the real log here)",
                 th_font(14, TH_FONT_REGULAR), TH_HEX_MUTED);
        th_label(logs_box, "[mock] discovery: 3 computers on 192.168.1.0/24",
                 th_font(14, TH_FONT_REGULAR), TH_HEX_MUTED);
        th_label(logs_box, "[mock] no errors", th_font(14, TH_FONT_REGULAR), TH_HEX_GREEN);
    }
    ui_app_set_status("Logs refreshed (mock)");
}

static void guide_clicked(lv_event_t *e)
{
    (void)e;
    ui_app_open_guide(1);
}

static void more_clicked(lv_event_t *e)
{
    const char *name = (const char *)lv_event_get_user_data(e);
    char buf[192];
    snprintf(buf, sizeof(buf), "%s: details/fingerprint/remove live here (mock)", name);
    ui_app_set_status(buf);
}

static void section_title(lv_obj_t *page, const char *text)
{
    th_label(page, text, th_font(18, TH_FONT_BOLD), TH_HEX_TEXT);
}

/* Screenshot harness: scroll the settings page to the mouse card. */
static lv_obj_t *mouse_card;
void ui_settings_scroll_to_mouse(void)
{
    if(mouse_card) lv_obj_scroll_to_view(mouse_card, LV_ANIM_OFF);
}

lv_obj_t *ui_settings_create(lv_obj_t *parent)
{
    lv_obj_t *page = lv_obj_create(parent);
    lv_obj_set_style_bg_opa(page, LV_OPA_TRANSP, 0);
    lv_obj_set_style_border_width(page, 0, 0);
    lv_obj_set_size(page, lv_pct(100), lv_pct(100));
    lv_obj_set_flex_flow(page, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_style_pad_all(page, 12, 0);
    lv_obj_set_style_pad_row(page, 12, 0);
    lv_obj_set_scrollbar_mode(page, LV_SCROLLBAR_MODE_AUTO);

    /* ---- This computer (flat row, Slint General parity) -------------- */
    lv_obj_t *name_card = th_flat(page);
    lv_obj_set_width(name_card, lv_pct(100));
    lv_obj_set_height(name_card, 36);
    lv_obj_set_style_pad_column(name_card, 12, 0);
    lv_obj_set_flex_align(name_card, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    th_label(name_card, "Computer name", th_font(17, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    name_ta = lv_textarea_create(name_card);
    lv_textarea_set_one_line(name_ta, true);
    lv_textarea_set_placeholder_text(name_ta, "friendly name");
    lv_textarea_set_text(name_ta, backend_stub_self_name());
    lv_obj_set_size(name_ta, 230, 36);
    th_apply_textarea(name_ta);
    lv_obj_t *save = th_button(name_card, "Save", TH_BTN_SECONDARY, 90, 36);
    lv_obj_add_event_cb(save, save_name_clicked, LV_EVENT_CLICKED, NULL);
    th_spacer(name_card);

    /* ---- General toggles (flat list, Slint parity) -------------------- */
    lv_obj_t *gen = th_flat(page);
    lv_obj_set_flex_flow(gen, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(gen, lv_pct(100));
    /* 9 toggle rows (36) + clipboard row (36) + pads/gaps. Explicit:
     * flex auto-height under-measured this list and clipped rows. */
    lv_obj_set_height(gen, 380);
    lv_obj_set_style_pad_row(gen, 2, 0);
    ui_widgets_toggle_row(gen, "Control login, lock and startup screens", 0, toggle_changed, NULL);
    ui_widgets_toggle_row(gen, "Switch computers with Ctrl+Shift+number", 1, toggle_changed, NULL);
    ui_widgets_toggle_row(gen, "Sync text clipboard", 1, toggle_changed, NULL);
    ui_widgets_toggle_row(gen, "Reverse scroll on the other computer", 0, toggle_changed, NULL);
    ui_widgets_toggle_row(gen, "Find nearby computers (auto-discovery)", 1, toggle_changed, NULL);
    ui_widgets_toggle_row(gen, "Manual control (typed address / pairing code)", 0, toggle_changed, NULL);
    ui_widgets_toggle_row(gen, "Start when I log in", 1, toggle_changed, NULL);
    ui_widgets_toggle_row(gen, "Reconnect at startup", 0, toggle_changed, NULL);
    ui_widgets_toggle_row(gen, "Dark theme (DESIGN C is dark-only here)", 1, toggle_changed, NULL);

    /* Clipboard limit row inside the same card */
    lv_obj_t *clip_row = th_flat(gen);
    lv_obj_set_width(clip_row, lv_pct(100));
    lv_obj_set_height(clip_row, 36);
    lv_obj_set_flex_align(clip_row, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    th_label(clip_row, "Clipboard limit (MB)", th_font(17, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    th_spacer(clip_row);
    lv_obj_t *clip_ta = lv_textarea_create(clip_row);
    lv_textarea_set_one_line(clip_ta, true);
    lv_textarea_set_text(clip_ta, "2");
    lv_obj_set_size(clip_ta, 64, 36);
    th_apply_textarea(clip_ta);
    lv_obj_t *clip_save = th_button(clip_row, "Save", TH_BTN_SECONDARY, 80, 36);
    lv_obj_add_event_cb(clip_save, save_clip_clicked, LV_EVENT_CLICKED, NULL);

    /* ---- Mouse & trackpad: one virtual adapter per connection --------- */
    section_title(page, "Mouse & trackpad");
    {
        int nn = 0;
        const backend_peer_t *nearby2 = backend_stub_nearby(&nn);
        mouse_card = th_card(page);
        lv_obj_set_width(mouse_card, lv_pct(100));
        lv_obj_set_height(mouse_card, 64 + nn * 104);
        lv_obj_set_style_pad_row(mouse_card, 6, 0);
        lv_obj_t *note = th_label(
            mouse_card,
            "One virtual adapter per connection. Speeds apply on the controlled computer; change them here or there \xE2\x80\x94 the last change wins.",
            th_font(14, TH_FONT_REGULAR), TH_HEX_FAINT);
        lv_obj_set_width(note, lv_pct(100));
        lv_label_set_long_mode(note, LV_LABEL_LONG_WRAP);
        for(int i = 0; i < nn; i++) {
            char hdr[128];
            snprintf(hdr, sizeof(hdr), "%s \xE2\x80\x93 %s", nearby2[i].name, nearby2[i].address);
            th_label(mouse_card, hdr, th_font(16, TH_FONT_SEMIBOLD), TH_HEX_TEXT_2);
            const char *labels[2] = { "Pointer speed", "Scroll speed" };
            const int defaults[2] = { 4 + i, 5 };
            for(int k = 0; k < 2; k++) {
                lv_obj_t *srow = th_flat(mouse_card);
                lv_obj_set_width(srow, lv_pct(100));
                lv_obj_set_height(srow, 32);
                lv_obj_set_style_pad_column(srow, 10, 0);
                lv_obj_set_flex_align(srow, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
                lv_obj_clear_flag(srow, LV_OBJ_FLAG_SCROLLABLE);
                lv_obj_t *cap = th_label(srow, labels[k], th_font(15, TH_FONT_REGULAR), TH_HEX_TEXT_2);
                lv_obj_set_width(cap, 118);
                lv_obj_t *slider = lv_slider_create(srow);
                lv_obj_set_flex_grow(slider, 1);
                lv_obj_set_height(slider, 20);
                lv_slider_set_range(slider, 1, 10);
                lv_slider_set_value(slider, defaults[k], LV_ANIM_OFF);
                lv_obj_set_style_bg_color(slider, th_color(TH_HEX_GREEN), LV_PART_INDICATOR);
                lv_obj_set_style_bg_color(slider, th_color(TH_HEX_BORDER_STRONG), LV_PART_MAIN);
                lv_obj_set_style_bg_color(slider, th_color(0xFFFFFF), LV_PART_KNOB);
                lv_obj_set_style_radius(slider, 10, LV_PART_KNOB);
                char vbuf[8];
                snprintf(vbuf, sizeof(vbuf), "%d", defaults[k]);
                lv_obj_t *val = th_label(srow, vbuf, th_font(15, TH_FONT_REGULAR), TH_HEX_TEXT_2);
                lv_obj_set_width(val, 34);
                lv_obj_add_event_cb(slider, speed_slider_changed, LV_EVENT_VALUE_CHANGED, val);
            }
        }
    }

    /* ---- Allowed devices -------------------------------------------- */
    section_title(page, "Allowed devices");
    lv_obj_t *allowed = th_card(page);
    lv_obj_set_width(allowed, lv_pct(100));
    lv_obj_set_height(allowed, 186);
    lv_obj_set_style_pad_row(allowed, 4, 0);
    int n = 0;
    const backend_peer_t *nearby = backend_stub_nearby(&n);
    for(int i = 0; i < n; i++) {
        lv_obj_t *row = th_flat(allowed);
        lv_obj_set_width(row, lv_pct(100));
        lv_obj_set_height(row, 48);
        lv_obj_set_style_pad_column(row, 8, 0);
        lv_obj_set_flex_align(row, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        char num[16];
        snprintf(num, sizeof(num), "%d.", i + 1);
        lv_obj_t *num_lbl = th_label(row, num, th_font(22, TH_FONT_BOLD), TH_HEX_MUTED);
        lv_obj_set_width(num_lbl, 28);
        lv_obj_t *nm = th_label(row, nearby[i].name, th_font(17, TH_FONT_SEMIBOLD), TH_HEX_TEXT);
        lv_obj_set_width(nm, 220);
        lv_label_set_long_mode(nm, LV_LABEL_LONG_CLIP);
        /* SET-04 revised: centred dash between name and IP. */
        th_label(row, "-", th_font(17, TH_FONT_SEMIBOLD), TH_HEX_MUTED);
        lv_obj_t *ad = th_label(row, nearby[i].address, th_font(17, TH_FONT_REGULAR), TH_HEX_TEXT_2);
        lv_obj_set_flex_grow(ad, 1);
        ui_widgets_dot_state(row, nearby[i].driving, 10);
        lv_obj_t *more = th_button(row, "...", TH_BTN_SECONDARY, 32, 32);
        lv_obj_add_event_cb(more, more_clicked, LV_EVENT_CLICKED, (void *)nearby[i].name);
    }

    /* ---- Advanced ------------------------------------------------------ */
    section_title(page, "Advanced");
    lv_obj_t *adv = th_card(page);
    lv_obj_set_width(adv, lv_pct(100));
    lv_obj_set_height(adv, 302);

    lv_obj_t *fp_row = th_flat(adv);
    lv_obj_set_width(fp_row, lv_pct(100));
    lv_obj_set_height(fp_row, 26);
    lv_obj_set_style_pad_column(fp_row, 12, 0);
    th_label(fp_row, "Fingerprint", th_font(16, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    th_spacer(fp_row);
    th_label(fp_row, backend_stub_self_fingerprint(), th_font(14, TH_FONT_REGULAR), TH_HEX_MUTED);

    lv_obj_t *ver_row = th_flat(adv);
    lv_obj_set_width(ver_row, lv_pct(100));
    lv_obj_set_height(ver_row, 26);
    lv_obj_set_style_pad_column(ver_row, 12, 0);
    th_label(ver_row, "TheKVM LVGL UI (DESIGN C mock)", th_font(16, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    th_spacer(ver_row);
    th_label(ver_row, "screens only", th_font(14, TH_FONT_REGULAR), TH_HEX_FAINT);

    lv_obj_t *lay_row = th_flat(adv);
    lv_obj_set_width(lay_row, lv_pct(100));
    lv_obj_set_height(lay_row, 44);
    lv_obj_set_style_pad_column(lay_row, 12, 0);
    lv_obj_set_style_align(lay_row, LV_ALIGN_CENTER, 0);
    th_label(lay_row, "Nearby devices layout", th_font(16, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    th_spacer(lay_row);
    lv_obj_t *lay_dd = lv_dropdown_create(lay_row);
    lv_dropdown_set_options(lay_dd, "Stacked\nCommand bar\nGrid");
    lv_obj_set_size(lay_dd, 190, 40);
    th_apply_dropdown(lay_dd);
    lv_obj_add_event_cb(lay_dd, layout_changed, LV_EVENT_VALUE_CHANGED, NULL);

    lv_obj_t *log_row = th_flat(adv);
    lv_obj_set_width(log_row, lv_pct(100));
    lv_obj_set_height(log_row, 40);
    lv_obj_set_style_align(log_row, LV_ALIGN_CENTER, 0);
    lv_obj_set_style_pad_column(log_row, 12, 0);
    th_label(log_row, "Logs", th_font(16, TH_FONT_REGULAR), TH_HEX_TEXT_2);
    th_spacer(log_row);
    lv_obj_t *log_btn = th_button(log_row, "Refresh logs (mock)", TH_BTN_SECONDARY, 180, 38);
    lv_obj_add_event_cb(log_btn, logs_clicked, LV_EVENT_CLICKED, NULL);

    logs_box = lv_obj_create(adv);
    th_apply_flat(logs_box);
    lv_obj_set_flex_flow(logs_box, LV_FLEX_FLOW_COLUMN);
    lv_obj_set_width(logs_box, lv_pct(100));
    lv_obj_set_height(logs_box, 74);
    lv_obj_set_style_pad_row(logs_box, 4, 0);
    lv_obj_set_style_pad_left(logs_box, 12, 0);
    lv_obj_clear_flag(logs_box, LV_OBJ_FLAG_SCROLLABLE);

    /* ---- Guide entry ---------------------------------------------------- */
    lv_obj_t *guide_row = th_flat(page);
    lv_obj_set_width(guide_row, lv_pct(100));
    lv_obj_set_style_pad_column(guide_row, 12, 0);
    lv_obj_set_style_align(guide_row, LV_ALIGN_CENTER, 0);
    th_label(guide_row, "Guide", th_font(18, TH_FONT_REGULAR), TH_HEX_TEXT);
    th_spacer(guide_row);
    lv_obj_t *gbtn = th_button(guide_row, "Open guide", TH_BTN_PRIMARY, 140, 40);
    lv_obj_add_event_cb(gbtn, guide_clicked, LV_EVENT_CLICKED, NULL);

    lv_obj_t *gnote = th_label(page,
        "A one-minute graphical tour: Both ways / Server / Client, how switching works, and multiple computers.",
        th_font(14, TH_FONT_REGULAR), TH_HEX_FAINT);
    lv_obj_set_width(gnote, lv_pct(100));
    lv_label_set_long_mode(gnote, LV_LABEL_LONG_WRAP);

    return page;
}
