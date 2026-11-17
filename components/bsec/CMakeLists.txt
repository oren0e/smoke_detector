# ESP-IDF component wrapping Bosch's precompiled BSEC2 library.
# The Bosch files (inc/, lib/, config/) are fetched by ../../setup_bsec.sh.

idf_component_register(
    SRCS "bsec_config_shim.c"
    INCLUDE_DIRS "." "inc"
)

add_prebuilt_library(algobsec "${CMAKE_CURRENT_SOURCE_DIR}/lib/libalgobsec.a")
target_link_libraries(${COMPONENT_LIB} PUBLIC algobsec)
