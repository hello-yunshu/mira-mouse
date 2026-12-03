// SPDX-License-Identifier: AGPL-3.0-or-later
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <d3d11.h>
#include <dxgi1_6.h>
#include <DirectXPackedVector.h>
#include <wrl/client.h>
#include <algorithm>
#include <array>
#include <cmath>
#include <vector>

using Microsoft::WRL::ComPtr;
using DirectX::PackedVector::XMConvertFloatToHalf;

namespace {
constexpr UINT icon_size = 64;
constexpr UINT window_size = 80;
constexpr wchar_t window_class[] = L"MiraBatteryHDR";

struct Overlay {
    HWND window = nullptr;
    HMONITOR monitor = nullptr;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<IDXGIOutput6> output;
    ComPtr<IDXGISwapChain3> swap_chain;
    float sdr_white = 1.0f;
    float gain = 1.0f;
    bool attempted = false;

    void clear() {
        swap_chain.Reset();
        output.Reset();
        context.Reset();
        if (window) DestroyWindow(window);
        window = nullptr;
        monitor = nullptr;
    }
};

Overlay overlay;

LRESULT CALLBACK window_proc(HWND window, UINT message, WPARAM wparam, LPARAM lparam) {
    if (message == WM_NCHITTEST) return HTTRANSPARENT;
    if (message == WM_MOUSEACTIVATE) return MA_NOACTIVATE;
    return DefWindowProcW(window, message, wparam, lparam);
}

// scRGB uses 80 nits as its reference white. Respect the system's SDR white setting.
float sdr_white_for(HMONITOR monitor) {
    MONITORINFOEXW info = {};
    info.cbSize = sizeof(info);
    if (!GetMonitorInfoW(monitor, &info)) return 1.0f;
    UINT32 path_count = 0, mode_count = 0;
    if (GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &path_count, &mode_count) != ERROR_SUCCESS)
        return 1.0f;
    std::vector<DISPLAYCONFIG_PATH_INFO> paths(path_count);
    std::vector<DISPLAYCONFIG_MODE_INFO> modes(mode_count);
    if (QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &path_count, paths.data(), &mode_count,
                           modes.data(), nullptr) != ERROR_SUCCESS)
        return 1.0f;
    for (UINT32 i = 0; i < path_count; ++i) {
        const auto &path = paths[i];
        DISPLAYCONFIG_SOURCE_DEVICE_NAME name = {};
        name.header = {DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, sizeof(name),
                       path.sourceInfo.adapterId, path.sourceInfo.id};
        if (DisplayConfigGetDeviceInfo(&name.header) != ERROR_SUCCESS ||
            wcscmp(info.szDevice, name.viewGdiDeviceName) != 0)
            continue;
        DISPLAYCONFIG_SDR_WHITE_LEVEL white = {};
        white.header = {DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, sizeof(white),
                        path.targetInfo.adapterId, path.targetInfo.id};
        if (DisplayConfigGetDeviceInfo(&white.header) == ERROR_SUCCESS && white.SDRWhiteLevel > 0)
            return white.SDRWhiteLevel / 1000.0f;
    }
    return 1.0f;
}

bool open_overlay() {
    const HWND taskbar = FindWindowW(L"Shell_TrayWnd", nullptr);
    RECT bar = {};
    if (!taskbar || !GetWindowRect(taskbar, &bar)) return false;
    const HMONITOR monitor = MonitorFromWindow(taskbar, MONITOR_DEFAULTTONEAREST);
    MONITORINFO info = {};
    info.cbSize = sizeof(info);
    if (!GetMonitorInfoW(monitor, &info)) return false;

    ComPtr<IDXGIFactory2> factory;
    if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&factory)))) return false;
    ComPtr<IDXGIAdapter1> adapter;
    DXGI_OUTPUT_DESC1 display = {};
    bool hdr = false;

    for (UINT i = 0; SUCCEEDED(factory->EnumAdapters1(i, adapter.ReleaseAndGetAddressOf())); ++i) {
        ComPtr<IDXGIOutput> output;
        for (UINT j = 0; SUCCEEDED(adapter->EnumOutputs(j, output.ReleaseAndGetAddressOf())); ++j) {
            ComPtr<IDXGIOutput6> advanced;
            if (SUCCEEDED(output.As(&advanced)) && SUCCEEDED(advanced->GetDesc1(&display)) &&
                display.Monitor == monitor) {
                hdr = display.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                if (hdr) overlay.output = advanced;
                break;
            }
        }
        if (hdr) break;
    }
    if (!hdr) return false;
    overlay.monitor = monitor;
    overlay.sdr_white = sdr_white_for(monitor);
    overlay.gain = std::clamp(display.MaxLuminance / (80.0f * overlay.sdr_white), 1.0f, 2.6f);
    if (overlay.gain <= 1.0f) return false;

    ComPtr<ID3D11Device> device;
    if (FAILED(D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr, 0, nullptr, 0,
                                D3D11_SDK_VERSION, &device, nullptr, &overlay.context)))
        return false;

    const HINSTANCE instance = GetModuleHandleW(nullptr);
    WNDCLASSW wc = {};
    wc.lpfnWndProc = window_proc;
    wc.hInstance = instance;
    wc.lpszClassName = window_class;
    if (!RegisterClassW(&wc) && GetLastError() != ERROR_CLASS_ALREADY_EXISTS) return false;

    const int x = std::max(info.rcWork.left, info.rcWork.right - static_cast<int>(window_size) - 18);
    const int y = bar.top <= info.rcMonitor.top
        ? info.rcWork.top + 12
        : std::max(info.rcWork.top, info.rcWork.bottom - static_cast<int>(window_size) - 12);
    overlay.window = CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST |
                                    WS_EX_TRANSPARENT, window_class, L"", WS_POPUP,
                                    x, y, window_size, window_size, nullptr, nullptr, instance, nullptr);
    if (!overlay.window) return false;

    DXGI_SWAP_CHAIN_DESC1 desc = {};
    desc.Width = window_size;
    desc.Height = window_size;
    desc.Format = DXGI_FORMAT_R16G16B16A16_FLOAT;
    desc.SampleDesc.Count = 1;
    desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    desc.BufferCount = 2;
    desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    desc.AlphaMode = DXGI_ALPHA_MODE_IGNORE;
    ComPtr<IDXGISwapChain1> swap_chain;
    if (FAILED(factory->CreateSwapChainForHwnd(device.Get(), overlay.window, &desc, nullptr,
                                                nullptr, &swap_chain)) ||
        FAILED(swap_chain.As(&overlay.swap_chain)))
        return false;
    constexpr auto color_space = DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709;
    UINT support = 0;
    if (FAILED(overlay.swap_chain->CheckColorSpaceSupport(color_space, &support)) ||
        !(support & DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT) ||
        FAILED(overlay.swap_chain->SetColorSpace1(color_space)))
        return false;
    return true;
}

float linear_channel(unsigned char byte) {
    const float srgb = byte / 255.0f;
    return srgb <= 0.04045f ? srgb / 12.92f : std::pow((srgb + 0.055f) / 1.055f, 2.4f);
}

bool present(const unsigned char *rgba) {
    std::array<unsigned short, window_size * window_size * 4> pixels;
    constexpr UINT padding = (window_size - icon_size) / 2;
    for (UINT y = 0; y < window_size; ++y) {
        for (UINT x = 0; x < window_size; ++x) {
            auto *out = &pixels[(y * window_size + x) * 4];
            const bool inside = x >= padding && x < padding + icon_size &&
                                y >= padding && y < padding + icon_size;
            const auto *p = inside ? rgba + ((y - padding) * icon_size + (x - padding)) * 4 : nullptr;
            const float alpha = p ? p[3] / 255.0f : 0.0f;
            const float chroma = p ? (std::max({p[0], p[1], p[2]}) - std::min({p[0], p[1], p[2]})) / 255.0f : 0.0f;
            const float boost = 1.0f + (overlay.gain - 1.0f) * std::min(1.0f, chroma * 3.0f);
            for (UINT c = 0; c < 3; ++c) {
                const float ink = p ? linear_channel(p[c]) * boost : 0.0f;
                out[c] = XMConvertFloatToHalf((0.018f * (1.0f - alpha) + ink * alpha) * overlay.sdr_white);
            }
            out[3] = XMConvertFloatToHalf(1.0f);
        }
    }
    ComPtr<ID3D11Texture2D> buffer;
    if (FAILED(overlay.swap_chain->GetBuffer(0, IID_PPV_ARGS(&buffer)))) return false;
    overlay.context->UpdateSubresource(buffer.Get(), 0, nullptr, pixels.data(),
                                       window_size * 4 * sizeof(pixels[0]), 0);
    const HRESULT result = overlay.swap_chain->Present(0, DXGI_PRESENT_DO_NOT_WAIT);
    if (result == DXGI_ERROR_WAS_STILL_DRAWING) return true;
    if (FAILED(result)) return false;
    if (!IsWindowVisible(overlay.window)) ShowWindow(overlay.window, SW_SHOWNOACTIVATE);
    return true;
}
} // namespace

// Called on the UI thread. A null frame ends the sequence, including on disconnect.
extern "C" void mira_tray_windows_hdr(const unsigned char *rgba) {
    if (!rgba) {
        overlay.clear();
        overlay.attempted = false;
        return;
    }
    if (!overlay.attempted) {
        overlay.attempted = true;
        if (!open_overlay()) overlay.clear();
    }
    if (!overlay.window) return;
    DXGI_OUTPUT_DESC1 display = {};
    const HWND taskbar = FindWindowW(L"Shell_TrayWnd", nullptr);
    if (!taskbar || MonitorFromWindow(taskbar, MONITOR_DEFAULTTONEAREST) != overlay.monitor ||
        FAILED(overlay.output->GetDesc1(&display)) ||
        display.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 ||
        !present(rgba)) {
        overlay.clear();
    }
}
