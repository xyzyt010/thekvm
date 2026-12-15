/* TheKVM LVGL UI (DESIGN C) - lv_conf.h for LVGL 9.3
 *
 * Minimal config on top of LVGL's internal defaults (lv_conf_internal.h
 * supplies every value not set here). Only what DESIGN C needs is pinned:
 * 32-bit colour, Montserrat built-in fonts, C-library stdlib, no LVGL
 * OS display drivers (we ship our own SDL/offscreen drivers in src/).
 */
#ifndef LV_CONF_H
#define LV_CONF_H

/* --- Static-link fix for MSVC -------------------------------------------
 * LVGL 9.3's CMake unconditionally adds
 *   LV_ATTRIBUTE_EXTERN_DATA=__declspec(dllimport)   (INTERFACE)
 *   LV_ATTRIBUTE_EXTERN_DATA=__declspec(dllexport)   (PRIVATE)
 * on MSVC, which is correct for a shared build but breaks linking a
 * static lvgl.lib into an exe (every lv_*_class / font symbol is then
 * referenced through __imp_). We build LVGL statically, so cancel the
 * command-line definition here (lv_conf.h is included before any LVGL
 * header uses the macro) and pin it empty.
 */
#undef LV_ATTRIBUTE_EXTERN_DATA
#define LV_ATTRIBUTE_EXTERN_DATA

/* 32-bit colour -> XRGB8888-style framebuffer, trivial PPM conversion. */
#define LV_COLOR_DEPTH 32

/* Desktop app: use the C library malloc/string/sprintf (LV_STDLIB_CLIB),
 * not LVGL's small built-in pool allocator. In LVGL 9 the
 * LV_USE_STDLIB_* macros take the LV_STDLIB_* category value. */
#define LV_STDLIB_CLIB        1
#define LV_STDLIB_BUILTIN     0
#define LV_STDLIB_MICROPYTHON 0
#define LV_STDLIB_RTTHREAD    0
#define LV_USE_STDLIB_MALLOC  LV_STDLIB_CLIB
#define LV_USE_STDLIB_STRING  LV_STDLIB_CLIB
#define LV_USE_STDLIB_SPRINTF LV_STDLIB_CLIB

#define LV_USE_LOG 0

/* Built-in Montserrat (fallback only; primary text is TinyTTF Segoe UI
 * via th_font() so sizes/weights match production Slint exactly). */
#define LV_FONT_MONTSERRAT_12 1
#define LV_FONT_MONTSERRAT_14 1
#define LV_FONT_MONTSERRAT_16 1
#define LV_FONT_MONTSERRAT_18 1
#define LV_FONT_MONTSERRAT_20 1
#define LV_FONT_MONTSERRAT_24 1
#define LV_FONT_MONTSERRAT_28 1
#define LV_FONT_MONTSERRAT_32 1
#define LV_FONT_DEFAULT &lv_font_montserrat_14

/* TinyTTF: vector TTF at exact px sizes/weights (system Segoe UI on
 * Windows). File support loads the OS font files at startup. */
#define LV_USE_TINY_TTF 1
#if LV_USE_TINY_TTF
    #define LV_TINY_TTF_FILE_SUPPORT 1
    #define LV_TINY_TTF_CACHE_GLYPH_CNT 512
#endif

/* No LVGL-provided OS display drivers: ours live in src/driver_*.c. */
#define LV_USE_SDL         0
#define LV_USE_LINUX_FBDEV 0
#define LV_USE_LINUX_DRM   0
#define LV_USE_X11         0
#define LV_USE_WAYLAND     0
#define LV_USE_NUTTX       0

/* Widgets DESIGN C uses (most default on; pinned for clarity). */
#define LV_USE_BUTTON   1
#define LV_USE_LABEL    1
#define LV_USE_DROPDOWN 1
#define LV_USE_SWITCH   1
#define LV_USE_CHECKBOX 1
#define LV_USE_TEXTAREA 1

#endif /* LV_CONF_H */
