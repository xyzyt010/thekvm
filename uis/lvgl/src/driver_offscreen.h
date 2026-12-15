#ifndef DRIVER_OFFSCREEN_H
#define DRIVER_OFFSCREEN_H

#include "lvgl.h"
#include <stdint.h>
#include <stdbool.h>

/* Offscreen framebuffer display driver (the headless/CI driver, and the
 * fallback when SDL2 is unavailable).
 *
 * LVGL renders into a full-screen buffer; the flush callback copies each
 * drawn area into an owned 32-bit framebuffer. At any moment the
 * framebuffer can be dumped as a binary PPM (P6) screenshot - no window
 * system, GPU or display server involved. The SDL driver reuses the
 * same framebuffer copy helper and presents it in a window instead. */

#define OFFSCREEN_DEFAULT_W 960
#define OFFSCREEN_DEFAULT_H 640

/* Create the LVGL display + owned framebuffer. Returns the display. */
lv_display_t *driver_offscreen_init(int32_t w, int32_t h);

/* Resize the framebuffer + LVGL resolution in place (SDL window
 * resize / DPI change). Returns the display, or NULL on failure
 * (old buffers kept). */
lv_display_t *driver_offscreen_resize(int32_t w, int32_t h);

int32_t driver_offscreen_width(void);
int32_t driver_offscreen_height(void);
const uint32_t *driver_offscreen_pixels(void);

/* Copy one flushed LVGL area into the framebuffer (shared with SDL). */
void driver_offscreen_copy_area(const lv_area_t *area, const uint8_t *color_p);

/* Write the current framebuffer as a binary P6 PPM. Nonzero on success. */
int driver_offscreen_dump_ppm(const char *path);

void driver_offscreen_deinit(void);

#endif /* DRIVER_OFFSCREEN_H */
