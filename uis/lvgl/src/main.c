#include "lvgl.h"
#include "ui_app.h"
#include "ui_connect.h"
#include "ui_devices.h"
#include "ui_guide.h"
#include "backend_stub.h"
#include "driver_offscreen.h"
#ifdef THEKVM_UI_HAVE_SDL2
#include "driver_sdl.h"
#define SDL_MAIN_HANDLED 1 /* own main(); do not link SDL2main */
#include <SDL.h>
#endif
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* TheKVM LVGL UI (DESIGN C) - entry point.
 *
 *   thekvm-ui-lvgl                                  windowed (SDL2 build)
 *   thekvm-ui-lvgl --screenshot=out.ppm             headless render + PPM dump, exit
 *   thekvm-ui-lvgl --screen=devices --screenshot=devices.ppm
 *   thekvm-ui-lvgl --screen=pairing --screenshot=pairing.ppm
 *
 * Screens: connect (default) | devices | settings | guide | pairing |
 * incoming | linkreq | banners | rolepopup (pairing/incoming/linkreq =
 * Connect page with that inline ceremony visible; banners = Devices
 * page with both floating banners + toast; rolepopup = Connect page
 * with the role dropdown popup open).
 *
 * Without SDL2 there is no window to open: the app renders a few frames
 * offscreen and exits with a note (use --screenshot to see a screen).
 */

static void print_usage(const char *argv0)
{
    printf("Usage: %s [--screen=connect|devices|settings|guide|pairing|incoming|linkreq|banners|rolepopup]\n"
           "            [--screenshot=path.ppm] [--width=N --height=N]\n", argv0);
}

static int arg_equals(const char *arg, const char *name, const char **value)
{
    size_t n = strlen(name);
    if(strncmp(arg, name, n) == 0 && arg[n] == '=') {
        *value = arg + n + 1;
        return 1;
    }
    return 0;
}

/* Pump LVGL for `frames` fixed 16 ms steps and force one full refresh,
 * so layout + the first frame are settled before a screenshot. */
static void pump_frames(int frames)
{
    for(int i = 0; i < frames; i++) {
        lv_tick_inc(16);
        lv_timer_handler();
    }
    lv_obj_update_layout(lv_screen_active());
    lv_refr_now(lv_display_get_default());
    lv_timer_handler();
}

int main(int argc, char **argv)
{
    const char *screenshot = NULL;
    const char *screen = "connect";
    int32_t width = OFFSCREEN_DEFAULT_W;
    int32_t height = OFFSCREEN_DEFAULT_H;

    for(int i = 1; i < argc; i++) {
        const char *v = NULL;
        if(arg_equals(argv[i], "--screenshot", &v)) screenshot = v;
        else if(arg_equals(argv[i], "--screen", &v)) screen = v;
        else if(arg_equals(argv[i], "--width", &v)) width = (int32_t)atoi(v);
        else if(arg_equals(argv[i], "--height", &v)) height = (int32_t)atoi(v);
        else if(strcmp(argv[i], "-h") == 0 || strcmp(argv[i], "--help") == 0) {
            print_usage(argv[0]);
            return 0;
        } else {
            fprintf(stderr, "Unknown argument: %s\n", argv[i]);
            print_usage(argv[0]);
            return 2;
        }
    }

    lv_init();
    backend_stub_init();

    lv_display_t *disp = NULL;
    int use_sdl = 0;
#ifdef THEKVM_UI_HAVE_SDL2
    /* Windowed interactive mode only when no screenshot was requested;
     * headless/CI runs always take the offscreen path. */
    use_sdl = (screenshot == NULL);
#endif
    if(use_sdl) {
#ifdef THEKVM_UI_HAVE_SDL2
        if(!driver_sdl_init(width, height)) {
            fprintf(stderr, "SDL2 init failed (%s); falling back to offscreen\n", SDL_GetError());
            use_sdl = 0;
        } else {
            disp = lv_display_get_default();
        }
#endif
    }
    if(!disp) {
        disp = driver_offscreen_init(width, height);
        if(!disp) {
            fprintf(stderr, "offscreen display init failed\n");
            return 1;
        }
    }

    ui_app_build();

    /* Initial page (/ pairing dialog for --screen=pairing) */
    if(strcmp(screen, "devices") == 0) {
        ui_app_show_page(UI_PAGE_DEVICES);
    } else if(strcmp(screen, "settings") == 0) {
        ui_app_show_page(UI_PAGE_SETTINGS);
    } else if(strcmp(screen, "settingsmouse") == 0) {
        ui_app_show_page(UI_PAGE_SETTINGS);
        ui_settings_scroll_to_mouse();
    } else if(strcmp(screen, "guide") == 0) {
        ui_app_show_page(UI_PAGE_GUIDE);
    } else if(strcmp(screen, "pairing") == 0) {
        ui_app_show_page(UI_PAGE_CONNECT);
        ui_connect_show_outgoing("Studio-PC");
    } else if(strcmp(screen, "incoming") == 0) {
        ui_app_show_page(UI_PAGE_CONNECT);
        ui_connect_show_incoming_pairing("Studio-PC");
    } else if(strcmp(screen, "linkreq") == 0) {
        ui_app_show_page(UI_PAGE_CONNECT);
        ui_connect_show_incoming_link("Studio-PC");
    } else if(strcmp(screen, "banners") == 0) {
        ui_app_show_page(UI_PAGE_DEVICES);
        ui_app_show_pairing_banner("Studio-PC", backend_stub_pairing_code());
        ui_app_show_link_banner("Office-PC");
        ui_app_show_toast("File copied to Studio-PC | clip-test-file.txt (mock)");
    } else if(strcmp(screen, "allowed") == 0) {
        ui_app_show_page(UI_PAGE_DEVICES);
        lv_obj_update_layout(lv_screen_active());
        ui_devices_show_overflow(0);
    } else if(strcmp(screen, "sheetlive") == 0) {
        ui_app_show_page(UI_PAGE_DEVICES);
        ui_devices_open_discovery(0);
    } else if(strcmp(screen, "sheet") == 0) {
        ui_app_show_page(UI_PAGE_DEVICES);
        ui_devices_open_discovery(1);
    } else if(strcmp(screen, "details") == 0) {
        ui_app_show_page(UI_PAGE_DEVICES);
        ui_devices_show_details(0);
    } else if(strcmp(screen, "confirm") == 0) {
        ui_app_show_page(UI_PAGE_DEVICES);
        ui_devices_show_confirm(0);
    } else if(strcmp(screen, "rename") == 0) {
        ui_app_show_page(UI_PAGE_DEVICES);
        ui_devices_open_rename(0);
    } else if(strcmp(screen, "guide3") == 0) {
        ui_app_show_page(UI_PAGE_GUIDE);
        ui_guide_show_page(3);
    } else if(strcmp(screen, "guide4") == 0) {
        ui_app_show_page(UI_PAGE_GUIDE);
        ui_guide_show_page(4);
    } else if(strcmp(screen, "rolepopup") == 0) {
        ui_app_show_page(UI_PAGE_CONNECT);
        lv_obj_update_layout(lv_screen_active());
        ui_connect_open_role_popup();
    } else if(strcmp(screen, "connect") != 0) {
        fprintf(stderr, "Unknown --screen value: %s (using connect)\n", screen);
    }

    if(screenshot) {
        pump_frames(40);
        if(!driver_offscreen_dump_ppm(screenshot)) {
            fprintf(stderr, "failed to write screenshot: %s\n", screenshot);
            return 1;
        }
        printf("screenshot written: %s (%dx%d, screen=%s)\n",
               screenshot, (int)driver_offscreen_width(), (int)driver_offscreen_height(), screen);
        driver_offscreen_deinit();
        return 0;
    }

#ifdef THEKVM_UI_HAVE_SDL2
    if(use_sdl) {
        uint32_t last = SDL_GetTicks();
        while(driver_sdl_poll_events()) {
            uint32_t now = SDL_GetTicks();
            uint32_t delta = now - last;
            last = now;
            if(delta > 0) lv_tick_inc((uint32_t)delta);
            lv_timer_handler();
            SDL_Delay(5);
        }
        driver_sdl_deinit();
        driver_offscreen_deinit();
        return 0;
    }
#endif

    /* No SDL2 build and no screenshot requested: render briefly so it is
     * obvious the UI builds, then tell the user how to see a screen. */
    pump_frames(20);
    printf("thekvm-ui-lvgl: built without SDL2 (offscreen driver only).\n"
           "Re-run with --screenshot=out.ppm to render a screen to disk,\n"
           "or build with SDL2 installed for a windowed app. See README.md.\n");
    driver_offscreen_deinit();
    return 0;
}
