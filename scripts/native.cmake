# cmake -P scripts/native.cmake
# Build the isolated inference worker's shared library for this host.
cmake_minimum_required(VERSION 3.20)
find_package(Git REQUIRED)
get_filename_component(ROOT "${CMAKE_CURRENT_LIST_DIR}/.." ABSOLUTE)
set(REVISION 97ec89001d49c9b51e4f15d659e5175195c04af7)
if(NOT SOURCE_DIR)
    set(SOURCE_DIR "${ROOT}/target/audio.cpp/${REVISION}")
endif()
if(NOT BACKEND)
    set(BACKEND AUTO)
endif()
string(TOUPPER "${BACKEND}" BACKEND)
if(NOT BACKEND MATCHES "^(AUTO|CPU|CUDA|VULKAN|METAL)$")
    message(FATAL_ERROR "BACKEND must be AUTO, CPU, CUDA, VULKAN or METAL")
endif()
set(GPU_ARGS)
foreach(API CUDA VULKAN METAL)
    if(BACKEND STREQUAL API OR (BACKEND STREQUAL "AUTO" AND APPLE AND API STREQUAL "METAL"))
        list(APPEND GPU_ARGS "-DENGINE_ENABLE_${API}=ON")
    else()
        list(APPEND GPU_ARGS "-DENGINE_ENABLE_${API}=OFF")
    endif()
endforeach()
if(NOT BUILD_DIR)
    set(BUILD_DIR "${ROOT}/target/audio.cpp-build")
endif()
if(NOT OUTPUT_DIR)
    set(OUTPUT_DIR "${ROOT}/target/release")
endif()
if(NOT JOBS)
    set(JOBS 4)
endif()
function(run)
    execute_process(COMMAND ${ARGV} COMMAND_ERROR_IS_FATAL ANY)
endfunction()

if(NOT EXISTS "${SOURCE_DIR}/.git")
    run("${GIT_EXECUTABLE}" init "${SOURCE_DIR}")
    run("${GIT_EXECUTABLE}" -C "${SOURCE_DIR}" fetch --depth 1
        https://github.com/0xShug0/audio.cpp.git "${REVISION}")
    run("${GIT_EXECUTABLE}" -C "${SOURCE_DIR}" checkout --detach "${REVISION}")
endif()
execute_process(COMMAND "${GIT_EXECUTABLE}" -C "${SOURCE_DIR}" rev-parse HEAD
    OUTPUT_VARIABLE HEAD OUTPUT_STRIP_TRAILING_WHITESPACE COMMAND_ERROR_IS_FATAL ANY)
if(NOT HEAD STREQUAL REVISION)
    message(FATAL_ERROR "Expected audio.cpp ${REVISION} in ${SOURCE_DIR}")
endif()

run("${CMAKE_COMMAND}" -S "${SOURCE_DIR}" -B "${BUILD_DIR}"
    -DCMAKE_BUILD_TYPE=Release -DAUDIOCPP_MODEL_SET=custom
    -DAUDIOCPP_MODELS=ace_music,ace_step,stable_audio,moss_soundeffect,htdemucs
    -DAUDIOCPP_BUILD_C_API=ON -DAUDIOCPP_BUILD_NATIVE_MODEL_MANAGER=OFF
    -DAUDIOCPP_BUILD_SERVER_FRONTENDS=OFF -DENGINE_ENABLE_NATIVE_CPU=OFF
    -DENGINE_ENABLE_CPU_ALL_VARIANTS=OFF -DGGML_CCACHE=OFF ${GPU_ARGS})
run("${CMAKE_COMMAND}" --build "${BUILD_DIR}" --config Release --target audiocpp --parallel "${JOBS}")

if(WIN32)
    set(LIB audiocpp.dll)
elseif(APPLE)
    set(LIB libaudiocpp.dylib)
else()
    set(LIB libaudiocpp.so)
endif()
find_file(RUNTIME "${LIB}" PATHS "${BUILD_DIR}/bin/Release" "${BUILD_DIR}/bin"
    "${BUILD_DIR}/lib/Release" "${BUILD_DIR}/lib" "${BUILD_DIR}/Release" "${BUILD_DIR}"
    NO_DEFAULT_PATH REQUIRED)
get_filename_component(REAL_LIB "${RUNTIME}" REALPATH)
file(MAKE_DIRECTORY "${OUTPUT_DIR}")
run("${CMAKE_COMMAND}" -E copy_if_different "${REAL_LIB}" "${OUTPUT_DIR}/${LIB}")
message(STATUS "Installed ${OUTPUT_DIR}/${LIB}")
