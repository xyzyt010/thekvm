#include "driver_sdl.h"
#include "driver_offscreen.h"
#include "theme_c.h"

/* We provide our own main() and do not link SDL2main; stop SDL.h from
 * renaming main to SDL_main (which would break the link on Windows). */
#define SDL_MAIN_HANDLED 1
#include <SDL.h>
#include <stdlib.h>

/* SDL2 window driver. Only compiled when CMake found SDL2
 * (THEKVM_UI_HAVE_SDL2). The offscreen framebuffer is the single
 * source of pixels: LVGL flush copies into it (shared helper) and we
 * upload it as a texture each flush, so --screenshot works identically
 * in windowed and headless runs.
 *
 * Rendering resolution follows the WINDOW's pixel size (DPI-aware):
 * LVGL renders at real pixels, so text is crisp at 125%/150% display
 * scaling instead of a bitmap-stretched 960x640. SDL events arrive in
 * logical (DIP) coordinates and are scaled to LVGL pixels here.
 * Wheel input scrolls the object under the pointer directly
 * (apply_wheel): LVGL 9.3's enc_diff pointer path silently no-ops
 * until something has been pressed (last_pressed), which makes
 * hover-wheel dead. Touch (finger) input maps onto the same pointer
 * state. The window is resizable; a size change re-creates the
 * framebuffer/texture at the new pixel size. */

static SDL_Window *window;
static SDL_Renderer *renderer;
static SDL_Texture *texture;
static lv_indev_t *indev;
static lv_indev_data_t mouse_data;
static int32_t wheel_px;        /* accumulated wheel delta (LVGL px) */
static int lv_w, lv_h;          /* LVGL resolution (pixels) */
static double scale_x = 1.0;    /* SDL event coords -> LVGL px */
static double scale_y = 1.0;
static double display_density = 1.0; /* ddpi/96 of the window display */

static void sdl_flush(lv_display_t *disp, const lv_area_t *area, uint8_t *color_p)
{
    driver_offscreen_copy_area(area, color_p);
    const uint32_t *px = driver_offscreen_pixels();
    const int32_t w = driver_offscreen_width();
    const int32_t h = driver_offscreen_height();
    if(texture && px) {
        /* Framebuffer pixels are XRGB8888 (little-endian memory layout
         * B,G,R,X), which matches SDL_PIXELFORMAT_ARGB8888 on LE. */
        SDL_UpdateTexture(texture, NULL, px, (int)(w * (int32_t)sizeof(uint32_t)));
        SDL_RenderCopy(renderer, texture, NULL, NULL);
        SDL_RenderPresent(renderer);
    }
    (void)area;
    lv_display_flush_ready(disp);
}

static void mouse_read(lv_indev_t *drv, lv_indev_data_t *data)
{
    (void)drv;
    *data = mouse_data;
    /* No enc_diff: LVGL 9.3 pointer-diff wheel handling early-returns
     * unless something was pressed first (last_pressed), so hover-wheel
     * would silently do nothing. driver_sdl_poll_events scrolls the
     * scrollable ancestor directly instead (apply_wheel below). */
    data->enc_diff = 0;
}

/* ---- Keyboard indev ---------------------------------------------------
 * SDL_KEYDOWN/UP (specials) + SDL_TEXTINPUT (printable unicode) feed a
 * small FIFO consumed by a KEYPAD indev in the default focus group:
 * Tab/arrows navigate, Enter activates, and textareas actually accept
 * typing — all dead before this. */
typedef struct {
    uint32_t key;
    bool pressed;
} kb_ev_t;

static kb_ev_t kb_queue[128];
static int kb_head, kb_tail;
static uint32_t kb_last_key;

static void kb_enqueue(uint32_t key, bool pressed)
{
    int next = (kb_tail + 1) % (int)(sizeof(kb_queue) / sizeof(kb_queue[0]));
    if(next == kb_head) return; /* full: drop newest, never corrupt */
    kb_queue[kb_tail].key = key;
    kb_queue[kb_tail].pressed = pressed;
    kb_tail = next;
}

static void keypad_read(lv_indev_t *drv, lv_indev_data_t *data)
{
    (void)drv;
    if(kb_head != kb_tail) {
        kb_last_key = kb_queue[kb_head].key;
        data->key = kb_queue[kb_head].key;
        data->state = kb_queue[kb_head].pressed ? LV_INDEV_STATE_PRESSED
                                                  : LV_INDEV_STATE_RELEASED;
        kb_head = (kb_head + 1) % (int)(sizeof(kb_queue) / sizeof(kb_queue[0]));
    } else {
        data->key = kb_last_key;
        data->state = LV_INDEV_STATE_RELEASED;
    }
    data->enc_diff = 0;
}

static uint32_t sdl_key_to_lv(SDL_Keycode sym, bool shift)
{
    switch(sym) {
        case SDLK_RETURN:
        case SDLK_KP_ENTER: return LV_KEY_ENTER;
        case SDLK_BACKSPACE: return LV_KEY_BACKSPACE;
        case SDLK_ESCAPE: return LV_KEY_ESC;
        case SDLK_TAB: return shift ? LV_KEY_PREV : LV_KEY_NEXT;
        case SDLK_DELETE: return LV_KEY_DEL;
        case SDLK_LEFT: return LV_KEY_LEFT;
        case SDLK_RIGHT: return LV_KEY_RIGHT;
        case SDLK_UP: return LV_KEY_UP;
        case SDLK_DOWN: return LV_KEY_DOWN;
        case SDLK_HOME: return LV_KEY_HOME;
        case SDLK_END: return LV_KEY_END;
        default: return 0;
    }
}

/* Decode one UTF-8 codepoint; returns bytes consumed (0 = invalid). */
static int utf8_decode(const char *s, uint32_t *out)
{
    const unsigned char *u = (const unsigned char *)s;
    if(!u[0]) return 0;
    if(u[0] < 0x80) { *out = u[0]; return 1; }
    if((u[0] & 0xE0) == 0xC0 && u[1]) { *out = ((u[0] & 0x1F) << 6) | (u[1] & 0x3F); return 2; }
    if((u[0] & 0xF0) == 0xE0 && u[1] && u[2]) {
        *out = ((u[0] & 0x0F) << 12) | ((u[1] & 0x3F) << 6) | (u[2] & 0x3F);
        return 3;
    }
    if((u[0] & 0xF8) == 0xF0 && u[1] && u[2] && u[3]) {
        *out = ((u[0] & 0x07) << 18) | ((u[1] & 0x3F) << 12) | ((u[2] & 0x3F) << 6) | (u[3] & 0x3F);
        return 4;
    }
    return 0;
}

/* Scroll the scrollable ancestor of the object under the pointer by
 * the accumulated wheel delta (bounded, animated). */
static void apply_wheel(void)
{
    if(wheel_px == 0) return;
    lv_point_t pt;
    pt.x = mouse_data.point.x;
    pt.y = mouse_data.point.y;
    lv_obj_t *o = lv_indev_search_obj(lv_screen_active(), &pt);
    while(o && !lv_obj_has_flag(o, LV_OBJ_FLAG_SCROLLABLE)) {
        o = lv_obj_get_parent(o);
    }
    if(o) lv_obj_scroll_by_bounded(o, 0, wheel_px, LV_ANIM_ON);
    wheel_px = 0;
}

static lv_coord_t to_lv_x(int logical_x)
{
    return (lv_coord_t)(logical_x * scale_x + 0.5);
}

static lv_coord_t to_lv_y(int logical_y)
{
    return (lv_coord_t)(logical_y * scale_y + 0.5);
}

/* Query window pixel/logical sizes; returns LVGL pixel size to use
 * (capped so a 4K-fullscreen window stays sane). */
static void query_sizes(int *out_pw, int *out_ph, int *out_lw, int *out_lh)
{
    int pw = 0, ph = 0, lw = 0, lh = 0;
    SDL_GetWindowSizeInPixels(window, &pw, &ph);
    SDL_GetWindowSize(window, &lw, &lh);
    if(pw <= 0) pw = lw;
    if(ph <= 0) ph = lh;
    const int MAXW = 2560, MAXH = 1600;
    if(pw > MAXW) { ph = ph * MAXW / pw; pw = MAXW; }
    if(ph > MAXH) { pw = pw * MAXH / ph; ph = MAXH; }
    *out_pw = pw; *out_ph = ph; *out_lw = lw > 0 ? lw : pw; *out_lh = lh > 0 ? lh : ph;
}

static bool recreate_texture(int w, int h)
{
    if(texture) SDL_DestroyTexture(texture);
    texture = SDL_CreateTexture(renderer, SDL_PIXELFORMAT_ARGB8888,
                                SDL_TEXTUREACCESS_STREAMING, w, h);
    return texture != NULL;
}

static void handle_resize(void)
{
    int pw, ph, lw, lh;
    query_sizes(&pw, &ph, &lw, &lh);
    if(pw == lv_w && ph == lv_h) return;
    if(!driver_offscreen_resize(pw, ph)) return;
    if(!recreate_texture(pw, ph)) return;
    lv_w = pw; lv_h = ph;
    scale_x = (lw > 0 ? (double)pw / (double)lw : 1.0) / display_density;
    scale_y = (lh > 0 ? (double)ph / (double)lh : 1.0) / display_density;
    lv_obj_invalidate(lv_screen_active());
}

bool driver_sdl_init(int32_t w, int32_t h)
{
    int32_t want_w = w > 0 ? w : OFFSCREEN_DEFAULT_W;
    int32_t want_h = h > 0 ? h : OFFSCREEN_DEFAULT_H;

    /* Per-monitor DPI awareness BEFORE window creation: without it
     * Windows bitmap-stretches our window at 125%/150% scaling and
     * every glyph goes soft. */
    SDL_SetHint(SDL_HINT_WINDOWS_DPI_AWARENESS, "permonitorv2");

    if(SDL_Init(SDL_INIT_VIDEO) != 0) return false;

    window = SDL_CreateWindow("TheKVM | LVGL UI (DESIGN C, mock)",
                              SDL_WINDOWPOS_CENTERED, SDL_WINDOWPOS_CENTERED,
                              (int)want_w, (int)want_h,
                              SDL_WINDOW_SHOWN | SDL_WINDOW_RESIZABLE | SDL_WINDOW_ALLOW_HIGHDPI);
    if(!window) return false;

    int pw, ph, lw, lh;
    query_sizes(&pw, &ph, &lw, &lh);
    lv_w = pw; lv_h = ph;
    scale_x = lw > 0 ? (double)pw / (double)lw : 1.0;
    scale_y = lh > 0 ? (double)ph / (double)lh : 1.0;
    /* Two different ratios matter here:
     * - FONTS scale by pw/lw (drawable vs SDL-logical size).
     * - EVENTS need /(display density): SDL2 on Windows multiplies
     *   Win32 client coords by the display density (120dpi -> x1.25,
     *   measured), so without dividing, clicks drift increasingly
     *   bottom-right (the "button mapping" bug). LVGL coords are
     *   drawable pixels, hence ev_scale = (pw/lw)/density. */
    {
        double density = 1.0;
        float ddpi = 0.0f;
        int disp = SDL_GetWindowDisplayIndex(window);
        if(disp >= 0 && SDL_GetDisplayDPI(disp, &ddpi, NULL, NULL) == 0 && ddpi > 0.0f) {
            density = (double)ddpi / 96.0;
        }
        if(density > 0.5 && density < 4.0) {
            display_density = density;
            scale_x /= density;
            scale_y /= density;
        }
    }
    th_set_font_scale((float)((lw > 0 ? (double)pw / (double)lw : 1.0)));

    renderer = SDL_CreateRenderer(window, -1, SDL_RENDERER_ACCELERATED | SDL_RENDERER_PRESENTVSYNC);
    if(!renderer) renderer = SDL_CreateRenderer(window, -1, SDL_RENDERER_SOFTWARE);
    if(!renderer) return false;
    if(!recreate_texture(lv_w, lv_h)) return false;

    /* LVGL display backed by the shared offscreen framebuffer copy,
     * at WINDOW PIXEL resolution (crisp text at any DPI scale). */
    lv_display_t *disp = driver_offscreen_init(lv_w, lv_h);
    if(!disp) return false;
    lv_display_set_flush_cb(disp, sdl_flush);
    lv_display_set_default(disp);

    indev = lv_indev_create();
    if(indev) {
        lv_indev_set_type(indev, LV_INDEV_TYPE_POINTER);
        lv_indev_set_read_cb(indev, mouse_read);
    }
    /* Keyboard: KEYPAD indev in the default group (created before the
     * UI build so widgets join the group and can take key focus). */
    lv_indev_t *kb = lv_indev_create();
    if(kb) {
        lv_indev_set_type(kb, LV_INDEV_TYPE_KEYPAD);
        lv_indev_set_read_cb(kb, keypad_read);
        lv_group_t *grp = lv_group_create();
        lv_group_set_default(grp);
        lv_indev_set_group(kb, grp);
    }
    mouse_data.state = LV_INDEV_STATE_RELEASED;
    mouse_data.point.x = 0;
    mouse_data.point.y = 0;
    wheel_px = 0;
    return true;
}

lv_indev_t *driver_sdl_indev(void) { return indev; }

bool driver_sdl_poll_events(void)
{
    SDL_Event ev;
    while(SDL_PollEvent(&ev)) {
        switch(ev.type) {
            case SDL_QUIT:
                return false;
            case SDL_WINDOWEVENT:
                if(ev.window.event == SDL_WINDOWEVENT_SIZE_CHANGED) handle_resize();
                break;
            case SDL_MOUSEBUTTONDOWN:
                if(ev.button.button == SDL_BUTTON_LEFT) {
                    mouse_data.state = LV_INDEV_STATE_PRESSED;
                    mouse_data.point.x = to_lv_x(ev.button.x);
                    mouse_data.point.y = to_lv_y(ev.button.y);
                }
                break;
            case SDL_MOUSEBUTTONUP:
                if(ev.button.button == SDL_BUTTON_LEFT) {
                    mouse_data.state = LV_INDEV_STATE_RELEASED;
                    mouse_data.point.x = to_lv_x(ev.button.x);
                    mouse_data.point.y = to_lv_y(ev.button.y);
                }
                break;
            case SDL_MOUSEMOTION:
                mouse_data.point.x = to_lv_x(ev.motion.x);
                mouse_data.point.y = to_lv_y(ev.motion.y);
                break;
            case SDL_MOUSEWHEEL: {
                /* Accumulate pixels; apply_wheel (after the event loop)
                 * scrolls the scrollable ancestor at the pointer.
                 * Wheel down (y<0) => negative dy => reveal below. */
                int32_t y = ev.wheel.y;
                if(ev.wheel.direction == SDL_MOUSEWHEEL_FLIPPED) y = -y;
                wheel_px += y * 48;
                break;
            }
            case SDL_FINGERDOWN:
                mouse_data.state = LV_INDEV_STATE_PRESSED;
                mouse_data.point.x = (lv_coord_t)(ev.tfinger.x * (double)lv_w);
                mouse_data.point.y = (lv_coord_t)(ev.tfinger.y * (double)lv_h);
                break;
            case SDL_FINGERMOTION:
                mouse_data.point.x = (lv_coord_t)(ev.tfinger.x * (double)lv_w);
                mouse_data.point.y = (lv_coord_t)(ev.tfinger.y * (double)lv_h);
                break;
            case SDL_FINGERUP:
                mouse_data.state = LV_INDEV_STATE_RELEASED;
                mouse_data.point.x = (lv_coord_t)(ev.tfinger.x * (double)lv_w);
                mouse_data.point.y = (lv_coord_t)(ev.tfinger.y * (double)lv_h);
                break;
            case SDL_KEYDOWN: {
                /* Specials only here; printables arrive via TEXTINPUT. */
                bool shift = (ev.key.keysym.mod & KMOD_SHIFT) != 0;
                uint32_t k = sdl_key_to_lv(ev.key.keysym.sym, shift);
                if(k) kb_enqueue(k, true);
                break;
            }
            case SDL_KEYUP: {
                bool shift = (ev.key.keysym.mod & KMOD_SHIFT) != 0;
                uint32_t k = sdl_key_to_lv(ev.key.keysym.sym, shift);
                if(k) kb_enqueue(k, false);
                break;
            }
            case SDL_TEXTINPUT: {
                const char *s = ev.text.text;
                while(*s) {
                    uint32_t cp = 0;
                    int n = utf8_decode(s, &cp);
                    if(n <= 0) break;
                    if(cp >= 32 && cp != 127) {
                        kb_enqueue(cp, true);
                        kb_enqueue(cp, false);
                    }
                    s += n;
                }
                break;
            }
            default:
                break;
        }
    }
    apply_wheel();
    return true;
}

void driver_sdl_deinit(void)
{
    if(texture) SDL_DestroyTexture(texture);
    if(renderer) SDL_DestroyRenderer(renderer);
    if(window) SDL_DestroyWindow(window);
    SDL_Quit();
    texture = NULL; renderer = NULL; window = NULL;
}
