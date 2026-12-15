#include "ui_pairing.h"
#include "ui_connect.h"
#include "ui_app.h"
#include "theme_c.h"
#include "backend_stub.h"
#include <stdio.h>

/* Pairing approval dialog (modal overlay).
 * backend_stub seam: Allow/Deny currently flip mock state on the
 * Connect screen; hook the real daemon pairing RPCs in here later. */

static lv_obj_t *overlay;
static lv_obj_t *title_lbl;
static lv_obj_t *msg_lbl;
static lv_obj_t *code_lbl;
static lv_obj_t *allow_btn;
static lv_obj_t *deny_btn;

static void allow_clicked(lv_event_t *e)
{
    (void)e;
    ui_pairing_hide();
    ui_connect_on_pairing_allowed();
    ui_app_set_status("Pairing approved (mock) | link established");
}

static void deny_clicked(lv_event_t *e)
{
    (void)e;
    ui_pairing_hide();
    ui_connect_on_pairing_denied();
    ui_app_set_status("Pairing denied (mock)");
}

void ui_pairing_create(void)
{
    overlay = lv_obj_create(lv_layer_top());
    lv_obj_set_size(overlay, lv_pct(100), lv_pct(100));
    lv_obj_set_style_bg_color(overlay, th_color(0x000000), 0);
    lv_obj_set_style_bg_opa(overlay, 150, 0);
    lv_obj_set_style_border_width(overlay, 0, 0);
    lv_obj_set_style_pad_all(overlay, 0, 0);
    lv_obj_clear_flag(overlay, LV_OBJ_FLAG_SCROLLABLE);

    /* Centered card, content-sized height (Slint surface parity:
     * sentence-case amber header 15/700, code 29/800 ls6, no invented
     * hint/fingerprint lines, Deny is secondary not red). */
    lv_obj_t *card = th_card(overlay);
    lv_obj_set_width(card, 440);
    lv_obj_set_height(card, 242); /* explicit: flex auto-height under-measures */
    lv_obj_align(card, LV_ALIGN_CENTER, 0, 0);
    lv_obj_set_style_pad_all(card, 24, 0);
    lv_obj_set_style_pad_row(card, 12, 0);
    lv_obj_set_style_align(card, LV_ALIGN_CENTER, 0);

    title_lbl = th_label(card, "Incoming pairing | Studio-PC", th_font(15, TH_FONT_BOLD), TH_HEX_AMBER);
    lv_obj_set_width(title_lbl, lv_pct(100));
    lv_obj_set_style_text_align(title_lbl, LV_TEXT_ALIGN_CENTER, 0);

    msg_lbl = th_label(card, "Studio-PC wants to connect to this computer.",
                       th_font(15, TH_FONT_REGULAR), TH_HEX_TEXT);
    lv_obj_set_width(msg_lbl, lv_pct(100));
    lv_obj_set_style_text_align(msg_lbl, LV_TEXT_ALIGN_CENTER, 0);
    lv_label_set_long_mode(msg_lbl, LV_LABEL_LONG_WRAP);

    /* Six-digit verification code: 29/800, letter-spacing 6, unspaced
     * digits (spacing comes from the style, like Slint). */
    code_lbl = th_label(card, backend_stub_pairing_code(), th_font(29, TH_FONT_XBOLD), TH_HEX_GREEN);
    lv_obj_set_style_text_letter_space(code_lbl, 6, 0);
    lv_obj_set_width(code_lbl, lv_pct(100));
    lv_obj_set_style_text_align(code_lbl, LV_TEXT_ALIGN_CENTER, 0);

    /* Auto-connect checkbox (centered via a row) */
    lv_obj_t *cbrow = th_flat(card);
    lv_obj_set_width(cbrow, lv_pct(100));
    lv_obj_set_height(cbrow, 28);
    lv_obj_set_style_pad_column(cbrow, 0, 0);
    th_spacer(cbrow);
    lv_obj_t *cb = lv_checkbox_create(cbrow);
    lv_checkbox_set_text(cb, "Auto-connect this computer next time");
    th_apply_checkbox(cb);
    lv_obj_add_state(cb, LV_STATE_CHECKED); /* Slint default: on */
    th_spacer(cbrow);

    /* Allow / Deny */
    lv_obj_t *brow = th_flat(card);
    lv_obj_set_width(brow, lv_pct(100));
    lv_obj_set_height(brow, 36);
    lv_obj_set_style_pad_column(brow, 14, 0);
    th_spacer(brow);
    allow_btn = th_button(brow, "Allow", TH_BTN_PRIMARY, 96, 36);
    lv_obj_add_event_cb(allow_btn, allow_clicked, LV_EVENT_CLICKED, NULL);
    deny_btn = th_button(brow, "Deny", TH_BTN_SECONDARY, 96, 36);
    lv_obj_add_event_cb(deny_btn, deny_clicked, LV_EVENT_CLICKED, NULL);
    th_spacer(brow);

    lv_obj_add_flag(overlay, LV_OBJ_FLAG_HIDDEN);
}

void ui_pairing_show(const char *peer_name, const char *address, int incoming)
{
    char buf[160];
    lv_obj_t *allow_lbl = lv_obj_get_child(allow_btn, 0);
    lv_obj_t *deny_lbl = lv_obj_get_child(deny_btn, 0);
    if(incoming) {
        snprintf(buf, sizeof(buf), "Incoming pairing | %s", peer_name);
        lv_label_set_text(title_lbl, buf);
        snprintf(buf, sizeof(buf), "%s wants to connect to this computer.", peer_name);
        if(allow_lbl) lv_label_set_text(allow_lbl, "Allow");
        if(deny_lbl) lv_label_set_text(deny_lbl, "Deny");
        lv_obj_set_width(allow_btn, 96);
        lv_obj_set_width(deny_btn, 96);
    } else {
        snprintf(buf, sizeof(buf), "Does %s show this code?", peer_name);
        lv_label_set_text(title_lbl, buf);
        buf[0] = '\0';
        if(allow_lbl) lv_label_set_text(allow_lbl, "Codes match");
        if(deny_lbl) lv_label_set_text(deny_lbl, "Cancel");
        lv_obj_set_width(allow_btn, 110);
        lv_obj_set_width(deny_btn, 110);
    }
    lv_label_set_text(msg_lbl, buf);
    lv_label_set_text(code_lbl, backend_stub_pairing_code());
    (void)address;
    lv_obj_clear_flag(overlay, LV_OBJ_FLAG_HIDDEN);
    lv_obj_move_foreground(overlay);
}

void ui_pairing_hide(void)
{
    if(overlay) lv_obj_add_flag(overlay, LV_OBJ_FLAG_HIDDEN);
}
