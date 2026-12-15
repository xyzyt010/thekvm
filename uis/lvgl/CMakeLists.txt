cmake_minimum_required(VERSION 3.20)
project(thekvm_ui_lvgl_c C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
if(NOT CMAKE_BUILD_TYPE AND NOT CMAKE_CONFIGURATION_TYPES)
  set(CMAKE_BUILD_TYPE Release CACHE STRING "" FORCE)
endif()

# ---------------------------------------------------------------------------
# LVGL 9.x via FetchContent (git clone from GitHub at configure time).
# No vendored copy: delete the build dir to re-fetch / change LVGL version.
# ---------------------------------------------------------------------------
include(FetchContent)

# LVGL 9.3 desktop CMake names these CONFIG_* (see env_support/cmake/os_desktop.cmake).
set(CONFIG_LV_BUILD_EXAMPLES OFF CACHE BOOL "" FORCE)
set(CONFIG_LV_BUILD_DEMOS OFF CACHE BOOL "" FORCE)
# Static lvgl.lib (single portable exe); see the LV_ATTRIBUTE_EXTERN_DATA
# note in lv_conf.h for the MSVC static-link fix.
set(BUILD_SHARED_LIBS OFF CACHE BOOL "" FORCE)

FetchContent_Declare(
  lvgl
  GIT_REPOSITORY https://github.com/lvgl/lvgl.git
  GIT_TAG        v9.3.0
  GIT_SHALLOW    TRUE
)
FetchContent_MakeAvailable(lvgl)

# Point LVGL at the lv_conf.h sitting next to this CMakeLists.txt
# (LV_CONF_INCLUDE_SIMPLE makes lv_conf_internal.h do #include "lv_conf.h").
if(TARGET lvgl)
  target_compile_definitions(lvgl PUBLIC LV_CONF_INCLUDE_SIMPLE)
  target_include_directories(lvgl PUBLIC ${CMAKE_CURRENT_SOURCE_DIR})
endif()

# ---------------------------------------------------------------------------
# Display driver choice:
#   * SDL2 window when SDL2 is found (desktop interactive use), otherwise
#   * an offscreen framebuffer driver that can dump PPM screenshots.
# Force the offscreen driver (CI / headless) with -DTHEKVM_UI_FORCE_OFFSCREEN=ON
# ---------------------------------------------------------------------------
option(THEKVM_UI_FORCE_OFFSCREEN "Use the offscreen framebuffer driver even if SDL2 exists" OFF)

set(THEKVM_UI_HAVE_SDL2 OFF)
if(NOT THEKVM_UI_FORCE_OFFSCREEN)
  find_package(SDL2 QUIET)
  if(TARGET SDL2::SDL2 OR SDL2_FOUND)
    set(THEKVM_UI_HAVE_SDL2 ON)
  endif()
endif()
if(THEKVM_UI_HAVE_SDL2)
  message(STATUS "TheKVM LVGL UI: SDL2 found -> SDL window driver ENABLED (offscreen still available via --screenshot)")
else()
  message(STATUS "TheKVM LVGL UI: SDL2 not found -> offscreen framebuffer driver only (headless). Install SDL2 for a windowed build.")
endif()

add_executable(thekvm-ui-lvgl
  src/main.c
  src/backend_stub.c
  src/theme_c.c
  src/ui_widgets.c
  src/ui_app.c
  src/ui_connect.c
  src/ui_devices.c
  src/ui_settings.c
  src/ui_guide.c
  src/driver_offscreen.c
)
target_include_directories(thekvm-ui-lvgl PRIVATE src)
target_link_libraries(thekvm-ui-lvgl PRIVATE lvgl)
if(WIN32)
  target_sources(thekvm-ui-lvgl PRIVATE src/thekvm-lvgl.rc)
endif()

if(THEKVM_UI_HAVE_SDL2)
  target_sources(thekvm-ui-lvgl PRIVATE src/driver_sdl.c)
  target_compile_definitions(thekvm-ui-lvgl PRIVATE THEKVM_UI_HAVE_SDL2=1)
  if(TARGET SDL2::SDL2)
    target_link_libraries(thekvm-ui-lvgl PRIVATE SDL2::SDL2)
  else()
    target_include_directories(thekvm-ui-lvgl PRIVATE ${SDL2_INCLUDE_DIRS})
    target_link_libraries(thekvm-ui-lvgl PRIVATE ${SDL2_LIBRARIES})
  endif()
endif()

if(MSVC)
  target_compile_options(thekvm-ui-lvgl PRIVATE /W3 /permissive-)
  # App is a console app (prints status lines); no WINDOWS subsystem switch.
else()
  target_compile_options(thekvm-ui-lvgl PRIVATE -Wall -Wextra)
  target_link_libraries(thekvm-ui-lvgl PRIVATE m)
endif()

enable_testing()
add_test(NAME connect_screenshot
  COMMAND thekvm-ui-lvgl --screen=connect --screenshot=${CMAKE_CURRENT_BINARY_DIR}/connect.ppm)
add_test(NAME devices_screenshot
  COMMAND thekvm-ui-lvgl --screen=devices --screenshot=${CMAKE_CURRENT_BINARY_DIR}/devices.ppm)
add_test(NAME settings_screenshot
  COMMAND thekvm-ui-lvgl --screen=settings --screenshot=${CMAKE_CURRENT_BINARY_DIR}/settings.ppm)
add_test(NAME guide_screenshot
  COMMAND thekvm-ui-lvgl --screen=guide --screenshot=${CMAKE_CURRENT_BINARY_DIR}/guide.ppm)
add_test(NAME pairing_screenshot
  COMMAND thekvm-ui-lvgl --screen=pairing --screenshot=${CMAKE_CURRENT_BINARY_DIR}/pairing.ppm)
add_test(NAME banners_screenshot
  COMMAND thekvm-ui-lvgl --screen=banners --screenshot=${CMAKE_CURRENT_BINARY_DIR}/banners.ppm)
set_tests_properties(connect_screenshot devices_screenshot settings_screenshot guide_screenshot pairing_screenshot banners_screenshot
  PROPERTIES PASS_REGULAR_EXPRESSION "screenshot written")
