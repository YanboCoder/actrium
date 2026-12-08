#pragma once

#include <winrt/Microsoft.ReactNative.h>

namespace actrium {
void RegisterGuestSvgProvider(winrt::Microsoft::ReactNative::IReactPackageBuilder const& builder);
}
