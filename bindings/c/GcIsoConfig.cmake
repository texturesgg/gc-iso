# Drop-in CMake package config for prebuilt gc-iso C release archives.
#
# Usage:
#   list(APPEND CMAKE_PREFIX_PATH "/path/to/gc-iso-c-<target>")
#   find_package(GcIso REQUIRED)
#   target_link_libraries(my_app PRIVATE GcIso::static)  # or GcIso::shared

get_filename_component(_gc_iso_root "${CMAKE_CURRENT_LIST_DIR}/../../.." ABSOLUTE)

if(NOT TARGET GcIso::static)
    if(WIN32 AND MSVC)
        set(_gc_iso_static_lib "${_gc_iso_root}/lib/gc_iso.lib")
    else()
        set(_gc_iso_static_lib "${_gc_iso_root}/lib/libgc_iso.a")
    endif()
    if(EXISTS "${_gc_iso_static_lib}")
        add_library(GcIso::static STATIC IMPORTED)
        set_target_properties(GcIso::static PROPERTIES
            IMPORTED_LOCATION "${_gc_iso_static_lib}"
            INTERFACE_INCLUDE_DIRECTORIES "${_gc_iso_root}/include"
            INTERFACE_COMPILE_DEFINITIONS "GC_ISO_STATIC"
        )
        if(WIN32)
            set_property(TARGET GcIso::static APPEND PROPERTY INTERFACE_LINK_LIBRARIES ws2_32 userenv bcrypt ntdll)
        else()
            set_property(TARGET GcIso::static APPEND PROPERTY INTERFACE_LINK_LIBRARIES pthread dl m)
        endif()
    endif()
endif()

if(NOT TARGET GcIso::shared)
    if(WIN32 AND MSVC)
        set(_gc_iso_shared_lib "${_gc_iso_root}/lib/gc_iso.dll")
        set(_gc_iso_import_lib "${_gc_iso_root}/lib/gc_iso.dll.lib")
    elseif(APPLE)
        set(_gc_iso_shared_lib "${_gc_iso_root}/lib/libgc_iso.dylib")
    else()
        set(_gc_iso_shared_lib "${_gc_iso_root}/lib/libgc_iso.so")
    endif()
    if(EXISTS "${_gc_iso_shared_lib}")
        add_library(GcIso::shared SHARED IMPORTED)
        set_target_properties(GcIso::shared PROPERTIES
            IMPORTED_LOCATION "${_gc_iso_shared_lib}"
            INTERFACE_INCLUDE_DIRECTORIES "${_gc_iso_root}/include"
        )
        if(DEFINED _gc_iso_import_lib AND EXISTS "${_gc_iso_import_lib}")
            set_target_properties(GcIso::shared PROPERTIES IMPORTED_IMPLIB "${_gc_iso_import_lib}")
        endif()
    endif()
endif()

if(NOT TARGET GcIso::GcIso)
    if(TARGET GcIso::static)
        add_library(GcIso::GcIso ALIAS GcIso::static)
    elseif(TARGET GcIso::shared)
        add_library(GcIso::GcIso ALIAS GcIso::shared)
    endif()
endif()

unset(_gc_iso_root)
unset(_gc_iso_static_lib)
unset(_gc_iso_shared_lib)
unset(_gc_iso_import_lib)
