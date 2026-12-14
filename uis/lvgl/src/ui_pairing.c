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

    /* Centered card */
    lv_obj_t *card = th_card(overlay);
    lv_obj_set_size(card, 480, 428);
    lv_obj_align(card, LV_ALIGN_CENTER, 0, 0);
    lv_obj_set_style_pad_all(card, 24, 0);
    lv_obj_set_style_pad_row(card, 12, 0);
    lv_obj_set_style_align(card, LV_ALIGN_CENTER, 0);

    title_lbl = th_label(card, "Incoming pairing request", &lv_font_montserrat_16, TH_HEX_AMBER);
    lv_obj_set_width(title_lbl, lv_pct(100));
    lv_obj_set_style_text_align(title_lbl, LV_TEXT_ALIGN_CENTER, 0);

    msg_lbl = th_label(card, "Studio-PC wants to connect to this computer.",
                       &lv_font_montserrat_18, TH_HEX_TEXT);
    lv_obj_set_width(msg_lbl, lv_pct(100));
    lv_obj_set_style_text_align(msg_lbl, LV_TEXT_ALIGN_CENTER, 0);
    lv_label_set_long_mode(msg_lbl, LV_LABEL_LONG_WRAP);

    /* Six-digit verification code, big and green like the Slint app. */
    code_lbl = th_label(card, backend_stub_pairing_code_spaced(), &lv_font_montserrat_32, TH_HEX_GREEN);
    lv_obj_set_width(code_lbl, lv_pct(100));
    lv_obj_set_style_text_align(code_lbl, LV_TEXT_ALIGN_CENTER, 0);

    lv_obj_t *hint = th_label(card, "Compare the six digits on BOTH screens. Allow only if they match.",
                              &lv_font_montserrat_14, TH_HEX_FAINT);
    lv_obj_set_width(hint, lv_pct(100));
    lv_obj_set_style_text_align(hint, LV_TEXT_ALIGN_CENTER, 0);
    lv_label_set_long_mode(hint, LV_LABEL_LONG_WRAP);

    lv_obj_t *fp = th_label(card, "192.168.1.41  |  fingerprint 7c:2e:91:04:aa:17 (mock)",
                            &lv_font_montserrat_14, TH_HEX_MUTED);
    lv_obj_set_width(fp, lv_pct(100));
    lv_obj_set_style_text_align(fp, LV_TEXT_ALIGN_CENTER, 0);

    /* Auto-connect checkbox (centered via a row) */
    lv_obj_t *cbrow = th_flat(card);
    lv_obj_set_width(cbrow, lv_pct(100));
    lv_obj_set_style_pad_column(cbrow, 0, 0);
    th_spacer(cbrow);
    lv_obj_t *cb = lv_checkbox_create(cbrow);
    lv_checkbox_set_text(cb, "Auto-connect this computer next time");
    th_apply_checkbox(cb);
    th_spacer(cbrow);

    /* Allow / Deny */
    lv_obj_t *brow = th_flat(card);
    lv_obj_set_width(brow, lv_pct(100));
    lv_obj_set_style_pad_column(brow, 14, 0);
    th_spacer(brow);
    lv_obj_t *allow = th_button(brow, "Allow", TH_BTN_PRIMARY, 150, 46);
    lv_obj_add_event_cb(allow, allow_clicked, LV_EVENT_CLICKED, NULL);
    lv_obj_t *deny = th_button(brow, "Deny", TH_BTN_DANGER, 150, 46);
    lv_obj_add_event_cb(deny, deny_clicked, LV_EVENT_CLICKED, NULL);
    th_spacer(brow);

    lv_obj_add_flag(overlay, LV_OBJ_FLAG_HIDDEN);
}

void ui_pairing_show(const char *peer_name, const char *address, int incoming)
{
    char buf[160];
    if(incoming) {
        lv_label_set_text(title_lbl, "INCOMING PAIRING REQUEST");
        snprintf(buf, sizeof(buf), "%s wants to connect to this computer.", peer_name);
    } else {
        lv_label_set_text(title_lbl, "VERIFY THE PAIRING CODE");
        snprintf(buf, sizeof(buf), "Does %s show this code?", peer_name);
    }
    lv_label_set_text(msg_lbl, buf);
    lv_label_set_text(code_lbl, backend_stub_pairing_code_spaced());
    (void)address; /* mock fingerprint line stays static; real backend fills it */
    lv_obj_clear_flag(overlay, LV_OBJ_FLAG_HIDDEN);
    lv_obj_move_foreground(overlay);
}

void ui_pairing_hide(void)
{
    if(overlay) lv_obj_add_flag(overlay, LV_OBJ_FLAG_HIDDEN);
}
