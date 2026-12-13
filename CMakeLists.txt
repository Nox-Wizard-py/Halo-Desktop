cmake_minimum_required(VERSION 3.20)

project(LumnOverlay LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

if (MSVC)
    add_compile_options(/W4 /permissive- /utf-8)
endif()

set(SOURCES
    src/main.cpp
    src/platform/Window.hpp
    src/platform/Window.cpp
    src/render/D3D11Renderer.hpp
    src/render/D3D11Renderer.cpp
    src/render/BackdropSampler.hpp
    src/render/BackdropSampler.cpp
    src/render/shaders/plasmaRim.hlsl
    src/render/shaders/liquidGlass.hlsl
    src/render/shaders/glassmorphism.hlsl
    src/audio/BassFilter.hpp
    src/audio/BassFilter.cpp
    src/audio/BeatDetector.hpp
    src/audio/BeatDetector.cpp
    src/audio/MusicSyncClock.hpp
    src/audio/MusicSyncClock.cpp
    src/audio/WasapiLoopback.hpp
    src/audio/WasapiLoopback.cpp
    src/media/ColorExtractor.hpp
    src/media/ColorExtractor.cpp
    src/media/MediaSessionWatcher.hpp
    src/media/MediaSessionWatcher.cpp
    src/bridge/HaloBridge.hpp
    src/bridge/HaloBridge.cpp
    src/ui/MediaCardRenderer.hpp
    src/ui/MediaCardRenderer.cpp
    src/ui/MediaCardWindow.hpp
    src/ui/MediaCardWindow.cpp
    src/settings/LightingSettings.hpp
    src/ui/LightingStudioWindow.hpp
    src/ui/LightingStudioWindow.cpp
    src/ui/AODWindow.hpp
    src/ui/AODWindow.cpp
    resources/halo.rc
)

# Runtime shaders are compiled dynamically at runtime via D3DCompileFromFile.
# Prevent MSBuild Visual Studio generator from attempting build-time FXCompile (error X3501: 'main': entrypoint not found).
set_source_files_properties(
    src/render/shaders/plasmaRim.hlsl
    src/render/shaders/liquidGlass.hlsl
    src/render/shaders/glassmorphism.hlsl
    PROPERTIES
        HEADER_FILE_ONLY TRUE
        VS_TOOL_OVERRIDE "None"
)

# Portable C++/WinRT Windows SDK include directory discovery
if (NOT WINRT_CPPWINRT_INCLUDE_DIR)
    # 1. Environment variables set by Visual Studio developer command prompt / vcvars
    if (DEFINED ENV{WindowsSdkDir} AND DEFINED ENV{WindowsSDKVersion})
        string(REGEX REPLACE "\\\\$" "" _SDK_VER "$ENV{WindowsSDKVersion}")
        set(_CANDIDATE "$ENV{WindowsSdkDir}Include/${_SDK_VER}/cppwinrt")
        if (EXISTS "${_CANDIDATE}")
            set(WINRT_CPPWINRT_INCLUDE_DIR "${_CANDIDATE}")
        endif()
    endif()

    # 2. Visual Studio Generator Windows target platform version
    if (NOT WINRT_CPPWINRT_INCLUDE_DIR AND CMAKE_VS_WINDOWS_TARGET_PLATFORM_VERSION)
        cmake_host_system_information(RESULT _KITS_ROOT QUERY WINDOWS_REGISTRY "HKLM/SOFTWARE/Microsoft/Windows Kits/Installed Roots" VALUE "KitsRoot10")
        if (NOT _KITS_ROOT)
            cmake_host_system_information(RESULT _KITS_ROOT QUERY WINDOWS_REGISTRY "HKLM/SOFTWARE/WOW6432Node/Microsoft/Windows Kits/Installed Roots" VALUE "KitsRoot10")
        endif()
        if (_KITS_ROOT)
            set(_CANDIDATE "${_KITS_ROOT}Include/${CMAKE_VS_WINDOWS_TARGET_PLATFORM_VERSION}/cppwinrt")
            if (EXISTS "${_CANDIDATE}")
                set(WINRT_CPPWINRT_INCLUDE_DIR "${_CANDIDATE}")
            endif()
        endif()
    endif()

    # 3. Fallback: Query newest installed SDK version from Windows Kits 10 Include directory
    if (NOT WINRT_CPPWINRT_INCLUDE_DIR)
        file(GLOB _CPPWINRT_DIRS "C:/Program Files (x86)/Windows Kits/10/Include/*/cppwinrt")
        if (_CPPWINRT_DIRS)
            list(SORT _CPPWINRT_DIRS COMPARE NATURAL ORDER DESCENDING)
            list(GET _CPPWINRT_DIRS 0 WINRT_CPPWINRT_INCLUDE_DIR)
        endif()
    endif()
endif()

if (WINRT_CPPWINRT_INCLUDE_DIR)
    message(STATUS "Discovered C++/WinRT include path: ${WINRT_CPPWINRT_INCLUDE_DIR}")
else()
    message(WARNING "Could not locate C++/WinRT include path automatically. Build may fail if winrt headers are not on include path.")
endif()

# Portable Rust / Cargo Integration (Phase 2A - Nexus)
find_program(CARGO_EXECUTABLE cargo
    HINTS "$ENV{CARGO_HOME}/bin" "$ENV{USERPROFILE}/.cargo/bin"
)
if (NOT CARGO_EXECUTABLE)
    message(FATAL_ERROR "Cargo executable not found. Please install Rust via rustup and ensure cargo is available on PATH.")
endif()

if (CMAKE_VS_PLATFORM_NAME)
    set(_HALO_TARGET_ARCH "${CMAKE_VS_PLATFORM_NAME}")
elseif (CMAKE_CXX_COMPILER_ARCHITECTURE_ID)
    set(_HALO_TARGET_ARCH "${CMAKE_CXX_COMPILER_ARCHITECTURE_ID}")
else()
    set(_HALO_TARGET_ARCH "${CMAKE_SYSTEM_PROCESSOR}")
endif()
string(TOLOWER "${_HALO_TARGET_ARCH}" _HALO_TARGET_ARCH_LOWER)

if (_HALO_TARGET_ARCH_LOWER MATCHES "arm64|aarch64")
    set(HALO_RUST_TARGET "aarch64-pc-windows-msvc")
elseif (_HALO_TARGET_ARCH_LOWER MATCHES "x64|amd64|x86_64")
    set(HALO_RUST_TARGET "x86_64-pc-windows-msvc")
else()
    message(FATAL_ERROR "Unsupported Windows target architecture '${_HALO_TARGET_ARCH}' for halo-bridge Rust target.")
endif()
message(STATUS "Halo Rust target triple: ${HALO_RUST_TARGET}")

set(HALO_RUST_MANIFEST "${CMAKE_CURRENT_SOURCE_DIR}/rust/Cargo.toml")
set(HALO_RUST_TARGET_DIR "${CMAKE_CURRENT_SOURCE_DIR}/rust/target")
set(HALO_RUST_LIB_DEBUG "${HALO_RUST_TARGET_DIR}/${HALO_RUST_TARGET}/debug/halo_bridge.lib")
set(HALO_RUST_LIB_RELEASE "${HALO_RUST_TARGET_DIR}/${HALO_RUST_TARGET}/release/halo_bridge.lib")

add_custom_target(halo_bridge_cargo ALL
    COMMAND "${CARGO_EXECUTABLE}" build
        --manifest-path "${HALO_RUST_MANIFEST}"
        --package halo-bridge
        --target "${HALO_RUST_TARGET}"
        --locked
        "$<IF:$<CONFIG:Debug>,--profile=dev,--release>"
    WORKING_DIRECTORY "${CMAKE_CURRENT_SOURCE_DIR}/rust"
    BYPRODUCTS
        "${HALO_RUST_LIB_DEBUG}"
        "${HALO_RUST_LIB_RELEASE}"
    COMMENT "Building Rust static library halo_bridge (${HALO_RUST_TARGET} / $<CONFIG>)"
    VERBATIM
)

add_library(halo_bridge STATIC IMPORTED GLOBAL)
set_target_properties(halo_bridge PROPERTIES
    IMPORTED_LOCATION_DEBUG "${HALO_RUST_LIB_DEBUG}"
    IMPORTED_LOCATION_RELEASE "${HALO_RUST_LIB_RELEASE}"
    IMPORTED_LOCATION_RELWITHDEBINFO "${HALO_RUST_LIB_RELEASE}"
    IMPORTED_LOCATION_MINSIZEREL "${HALO_RUST_LIB_RELEASE}"
    INTERFACE_INCLUDE_DIRECTORIES "${CMAKE_CURRENT_SOURCE_DIR}/rust/crates/halo-bridge/include"
    INTERFACE_LINK_LIBRARIES "kernel32;ntdll;userenv;ws2_32;dbghelp"
)
add_dependencies(halo_bridge halo_bridge_cargo)

add_executable(LumnOverlay WIN32 ${SOURCES})

target_include_directories(LumnOverlay PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/src
    ${CMAKE_CURRENT_SOURCE_DIR}/resources
    $<$<BOOL:${WINRT_CPPWINRT_INCLUDE_DIR}>:${WINRT_CPPWINRT_INCLUDE_DIR}>
)

target_link_libraries(LumnOverlay PRIVATE
    d3d11
    dxgi
    dcomp
    d3dcompiler
    d2d1
    dwrite
    user32
    gdi32
    shell32
    advapi32
    avrt
    ole32
    windowsapp
    windowscodecs
    shlwapi
    dwmapi
    comctl32
    comdlg32
    halo_bridge
)

# Ensure plasmaRim.hlsl and liquidGlass.hlsl are copied alongside the built executable
add_custom_command(TARGET LumnOverlay POST_BUILD
    COMMAND ${CMAKE_COMMAND} -E copy_if_different
        "${CMAKE_CURRENT_SOURCE_DIR}/src/render/shaders/plasmaRim.hlsl"
        "$<TARGET_FILE_DIR:LumnOverlay>/plasmaRim.hlsl"
    COMMAND ${CMAKE_COMMAND} -E copy_if_different
        "${CMAKE_CURRENT_SOURCE_DIR}/src/render/shaders/liquidGlass.hlsl"
        "$<TARGET_FILE_DIR:LumnOverlay>/liquidGlass.hlsl"
    COMMAND ${CMAKE_COMMAND} -E copy_if_different
        "${CMAKE_CURRENT_SOURCE_DIR}/src/render/shaders/glassmorphism.hlsl"
        "$<TARGET_FILE_DIR:LumnOverlay>/glassmorphism.hlsl"
    COMMENT "Copying HLSL shaders to target output directory"
)

# Automated Test Suite Target
option(BUILD_TESTING "Build the testing tree." ON)

if (BUILD_TESTING AND EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/tests/test_verification.cpp")
    enable_testing()

    add_executable(LumnVerification
        tests/test_verification.cpp
        src/platform/Window.cpp
        src/ui/MediaCardRenderer.cpp
        src/ui/MediaCardWindow.cpp
        src/ui/LightingStudioWindow.cpp
        src/ui/AODWindow.cpp
        src/render/BackdropSampler.cpp
        src/media/MediaSessionWatcher.cpp
        src/media/ColorExtractor.cpp
        src/bridge/HaloBridge.cpp
        src/audio/MusicSyncClock.cpp
        resources/halo.rc
    )

    target_include_directories(LumnVerification PRIVATE
        ${CMAKE_CURRENT_SOURCE_DIR}/src
        ${CMAKE_CURRENT_SOURCE_DIR}/resources
        $<$<BOOL:${WINRT_CPPWINRT_INCLUDE_DIR}>:${WINRT_CPPWINRT_INCLUDE_DIR}>
    )

    target_link_libraries(LumnVerification PRIVATE
        d3d11
        dxgi
        dcomp
        d3dcompiler
        d2d1
        dwrite
        user32
        gdi32
        shell32
        advapi32
        avrt
        ole32
        windowsapp
        windowscodecs
        shlwapi
        dwmapi
        comctl32
        comdlg32
        halo_bridge
    )

    add_test(NAME VerificationTest COMMAND LumnVerification)

    add_custom_command(TARGET LumnVerification POST_BUILD
        COMMAND ${CMAKE_COMMAND} -E copy_if_different
            "${CMAKE_CURRENT_SOURCE_DIR}/src/render/shaders/liquidGlass.hlsl"
            "$<TARGET_FILE_DIR:LumnVerification>/liquidGlass.hlsl"
        COMMAND ${CMAKE_COMMAND} -E copy_if_different
            "${CMAKE_CURRENT_SOURCE_DIR}/src/render/shaders/glassmorphism.hlsl"
            "$<TARGET_FILE_DIR:LumnVerification>/glassmorphism.hlsl"
        COMMENT "Copying liquidGlass.hlsl to verification output directory"
    )

    # Kyant0 Liquid Glass Prototype Target
    if (EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/tests/test_kyant_liquid_glass.cpp")
        add_executable(TestKyantLiquidGlass
            tests/test_kyant_liquid_glass.cpp
        )

        target_link_libraries(TestKyantLiquidGlass PRIVATE
            d3d11
            dxgi
            d3dcompiler
        )

        add_test(NAME KyantLiquidGlassTest COMMAND TestKyantLiquidGlass)

        add_custom_command(TARGET TestKyantLiquidGlass POST_BUILD
            COMMAND ${CMAKE_COMMAND} -E copy_if_different
                "${CMAKE_CURRENT_SOURCE_DIR}/tests/shaders/kyantLiquidGlass.hlsl"
                "$<TARGET_FILE_DIR:TestKyantLiquidGlass>/kyantLiquidGlass.hlsl"
            COMMENT "Copying kyantLiquidGlass.hlsl to test output directory"
        )
    endif()

    # Phase 4B.1: Interactive Liquid Glass Preview Target
    if (EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/tests/preview_liquid_glass.cpp")
        add_executable(PreviewKyantLiquidGlass
            tests/preview_liquid_glass.cpp
            src/render/BackdropSampler.cpp
        )

        target_include_directories(PreviewKyantLiquidGlass PRIVATE
            ${CMAKE_CURRENT_SOURCE_DIR}/src
        )

        target_link_libraries(PreviewKyantLiquidGlass PRIVATE
            d3d11
            dxgi
            d3dcompiler
            d2d1
            dwrite
            user32
            gdi32
            dwmapi
        )

        add_custom_command(TARGET PreviewKyantLiquidGlass POST_BUILD
            COMMAND ${CMAKE_COMMAND} -E copy_if_different
                "${CMAKE_CURRENT_SOURCE_DIR}/tests/shaders/kyantLiquidGlass.hlsl"
                "$<TARGET_FILE_DIR:PreviewKyantLiquidGlass>/kyantLiquidGlass.hlsl"
            COMMENT "Copying kyantLiquidGlass.hlsl to preview output directory"
        )
    endif()
endif()
