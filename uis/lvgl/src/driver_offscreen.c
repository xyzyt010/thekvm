#include "driver_offscreen.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* Offscreen framebuffer driver. See driver_offscreen.h.
 *
 * Colour format: LV_COLOR_DEPTH is 32 (lv_conf.h), so LVGL hands us
 * XRGB8888 pixels. The framebuffer stores them as uint32_t rows; the
 * PPM writer unpacks via lv_color_t channel fields, so no manual
 * byte-order assumptions are needed. */

static int32_t fb_w;
static int32_t fb_h;
static uint32_t *fb;          /* owned framebuffer, fb_w*fb_h pixels */
static uint8_t *draw_buf;     /* LVGL draw buffer (full-screen) */
static lv_display_t *the_disp;

void driver_offscreen_copy_area(const lv_area_t *area, const uint8_t *color_p)
{
    if(!fb || !area || !color_p) return;
    int32_t aw = area->x2 - area->x1 + 1;
    const uint32_t *src = (const uint32_t *)color_p;
    for(int32_t y = area->y1; y <= area->y2; y++) {
        if(y < 0 || y >= fb_h) continue;
        uint32_t *dst = &fb[y * fb_w + area->x1];
        memcpy(dst, src, (size_t)aw * sizeof(uint32_t));
        src += aw;
    }
}

static void offscreen_flush(lv_display_t *disp, const lv_area_t *area, uint8_t *color_p)
{
    driver_offscreen_copy_area(area, color_p);
    lv_display_flush_ready(disp);
}

lv_display_t *driver_offscreen_init(int32_t w, int32_t h)
{
    fb_w = w > 0 ? w : OFFSCREEN_DEFAULT_W;
    fb_h = h > 0 ? h : OFFSCREEN_DEFAULT_H;

    fb = (uint32_t *)calloc((size_t)fb_w * (size_t)fb_h, sizeof(uint32_t));
    draw_buf = (uint8_t *)malloc((size_t)fb_w * (size_t)fb_h * sizeof(uint32_t));
    if(!fb || !draw_buf) return NULL;

    lv_display_t *disp = lv_display_create(fb_w, fb_h);
    if(!disp) return NULL;
    lv_display_set_buffers(disp, draw_buf, NULL,
                           (uint32_t)fb_w * (uint32_t)fb_h * (uint32_t)sizeof(uint32_t),
                           LV_DISPLAY_RENDER_MODE_FULL);
    lv_display_set_flush_cb(disp, offscreen_flush);
    the_disp = disp;
    return disp;
}

lv_display_t *driver_offscreen_resize(int32_t w, int32_t h)
{
    if(!the_disp || w <= 0 || h <= 0) return NULL;
    uint32_t *nfb = (uint32_t *)calloc((size_t)w * (size_t)h, sizeof(uint32_t));
    uint8_t *nbuf = (uint8_t *)malloc((size_t)w * (size_t)h * sizeof(uint32_t));
    if(!nfb || !nbuf) { free(nfb); free(nbuf); return NULL; }
    free(fb); free(draw_buf);
    fb = nfb; draw_buf = nbuf; fb_w = w; fb_h = h;
    lv_display_set_buffers(the_disp, draw_buf, NULL,
                           (uint32_t)w * (uint32_t)h * (uint32_t)sizeof(uint32_t),
                           LV_DISPLAY_RENDER_MODE_FULL);
    lv_display_set_resolution(the_disp, w, h);
    return the_disp;
}

int32_t driver_offscreen_width(void)  { return fb_w; }
int32_t driver_offscreen_height(void) { return fb_h; }
const uint32_t *driver_offscreen_pixels(void) { return fb; }

int driver_offscreen_dump_ppm(const char *path)
{
    if(!path || !fb) return 0;
    FILE *f = fopen(path, "wb");
    if(!f) return 0;
    if(fprintf(f, "P6\n%d %d\n255\n", (int)fb_w, (int)fb_h) < 0) { fclose(f); return 0; }

    /* Framebuffer pixels are 32-bit (XRGB8888): lv_color32_t matches
     * that layout (blue, green, red, alpha bytes). */
    const lv_color32_t *px = (const lv_color32_t *)fb;
    /* Row buffer avoids a malloc-per-pixel; 960*3 bytes per row max spec
     * is unbounded, so stream pixel by pixel in small chunks. */
    uint8_t row[8192];
    size_t total = (size_t)fb_w * (size_t)fb_h;
    size_t i = 0;
    while(i < total) {
        size_t chunk = total - i;
        size_t cap = sizeof(row) / 3;
        if(chunk > cap) chunk = cap;
        for(size_t k = 0; k < chunk; k++) {
            lv_color32_t c = px[i + k];
            row[k * 3 + 0] = c.red;
            row[k * 3 + 1] = c.green;
            row[k * 3 + 2] = c.blue;
        }
        if(fwrite(row, 1, chunk * 3, f) != chunk * 3) { fclose(f); return 0; }
        i += chunk;
    }
    if(fclose(f) != 0) return 0;
    return 1;
}

void driver_offscreen_deinit(void)
{
    free(fb); fb = NULL;
    free(draw_buf); draw_buf = NULL;
}
