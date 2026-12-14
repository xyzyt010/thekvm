#include "driver_sdl.h"
#include "driver_offscreen.h"

/* We provide our own main() and do not link SDL2main; stop SDL.h from
 * renaming main to SDL_main (which would break the link on Windows). */
#define SDL_MAIN_HANDLED 1
#include <SDL.h>
#include <stdlib.h>

/* SDL2 window driver. Only compiled when CMake found SDL2
 * (THEKVM_UI_HAVE_SDL2). The offscreen framebuffer is the single
 * source of pixels: LVGL flush copies into it (shared helper) and we
 * upload it as a texture each flush, so --screenshot works identically
 * in windowed and headless runs. */

static SDL_Window *window;
static SDL_Renderer *renderer;
static SDL_Texture *texture;
static lv_indev_t *indev;
static lv_indev_data_t mouse_data;
static int sdl_w;
static int sdl_h;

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
}

bool driver_sdl_init(int32_t w, int32_t h)
{
    sdl_w = w > 0 ? w : OFFSCREEN_DEFAULT_W;
    sdl_h = h > 0 ? h : OFFSCREEN_DEFAULT_H;

    if(SDL_Init(SDL_INIT_VIDEO) != 0) return false;

    window = SDL_CreateWindow("TheKVM | LVGL UI (DESIGN C, mock)",
                              SDL_WINDOWPOS_CENTERED, SDL_WINDOWPOS_CENTERED,
                              (int)sdl_w, (int)sdl_h, SDL_WINDOW_SHOWN);
    if(!window) return false;
    renderer = SDL_CreateRenderer(window, -1, SDL_RENDERER_ACCELERATED | SDL_RENDERER_PRESENTVSYNC);
    if(!renderer) renderer = SDL_CreateRenderer(window, -1, SDL_RENDERER_SOFTWARE);
    if(!renderer) return false;
    texture = SDL_CreateTexture(renderer, SDL_PIXELFORMAT_ARGB8888,
                                SDL_TEXTUREACCESS_STREAMING, (int)sdl_w, (int)sdl_h);
    if(!texture) return false;

    /* LVGL display backed by the shared offscreen framebuffer copy. */
    lv_display_t *disp = driver_offscreen_init(sdl_w, sdl_h);
    if(!disp) return false;
    lv_display_set_flush_cb(disp, sdl_flush);
    lv_display_set_default(disp);

    indev = lv_indev_create();
    if(indev) {
        lv_indev_set_type(indev, LV_INDEV_TYPE_POINTER);
        lv_indev_set_read_cb(indev, mouse_read);
    }
    mouse_data.state = LV_INDEV_STATE_RELEASED;
    mouse_data.point.x = 0;
    mouse_data.point.y = 0;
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
            case SDL_MOUSEBUTTONDOWN:
                mouse_data.state = LV_INDEV_STATE_PRESSED;
                mouse_data.point.x = ev.button.x;
                mouse_data.point.y = ev.button.y;
                break;
            case SDL_MOUSEBUTTONUP:
                mouse_data.state = LV_INDEV_STATE_RELEASED;
                mouse_data.point.x = ev.button.x;
                mouse_data.point.y = ev.button.y;
                break;
            case SDL_MOUSEMOTION:
                mouse_data.point.x = ev.motion.x;
                mouse_data.point.y = ev.motion.y;
                break;
            default:
                break;
        }
    }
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
