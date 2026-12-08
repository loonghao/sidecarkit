cmake_minimum_required(VERSION 3.16)
project(sidecarkit_cpp LANGUAGES CXX)

add_library(sidecarkit_cpp INTERFACE)
target_compile_features(sidecarkit_cpp INTERFACE cxx_std_17)
target_include_directories(sidecarkit_cpp INTERFACE
    "${CMAKE_CURRENT_SOURCE_DIR}/include"
    "${CMAKE_CURRENT_SOURCE_DIR}/../../crates/sidecarkit-ffi/include"
)
