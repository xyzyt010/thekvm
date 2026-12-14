#ifndef DRIVER_SDL_H
#define DRIVER_SDL_H

#include "lvgl.h"
#include <stdbool.h>

/* SDL2 window driver (only compiled when SDL2 is found by CMake).
 * Presents the same owned framebuffer the offscreen driver uses, and
 * feeds mouse clicks/move into an LVGL pointer indev. */

bool driver_sdl_init(int32_t w, int32_t h);
lv_indev_t *driver_sdl_indev(void);

/* Pump SDL events (mouse state, quit). Returns false when the user
 * closed the window and the app should exit. */
bool driver_sdl_poll_events(void);

void driver_sdl_deinit(void);

#endif /* DRIVER_SDL_H */
