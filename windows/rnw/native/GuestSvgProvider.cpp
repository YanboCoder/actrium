#include "pch.h"
#include "GuestSvgProvider.h"

#include <d2d1_3.h>
#include <shlwapi.h>
#include <AutoDraw.h>
#include <winrt/Windows.Security.Cryptography.h>
#include <string_view>
#include <vector>

namespace actrium {
namespace {
namespace rn = winrt::Microsoft::ReactNative;
namespace comp = rn::Composition;
namespace graphics = winrt::Windows::Graphics::DirectX;
using winrt::Windows::Foundation::Size;

constexpr std::wstring_view SvgScheme = L"actrium-svg";
constexpr size_t MaxEncodedSvgSize = 512 * 1024;
constexpr float MaxSvgDimension = 4096;

comp::Experimental::IBrush DrawSvg(comp::Experimental::ICompositionContext const& context, Size size,
                                  std::vector<uint8_t> const& bytes) {
  winrt::com_ptr<IStream> stream;
  stream.attach(SHCreateMemStream(bytes.data(), static_cast<UINT>(bytes.size())));
  if (!stream)
    return nullptr;

  auto brush = context.CreateDrawingSurfaceBrush(
      size, graphics::DirectXPixelFormat::B8G8R8A8UIntNormalized, graphics::DirectXAlphaMode::Premultiplied);
  POINT offset{};
  ::Microsoft::ReactNative::Composition::AutoDrawDrawingSurface draw(brush, 1.0f, &offset);
  auto target = draw.GetRenderTarget();
  if (!target)
    return nullptr;

  winrt::com_ptr<ID2D1DeviceContext5> svgDevice;
  winrt::com_ptr<ID2D1SvgDocument> document;
  if (FAILED(target->QueryInterface(IID_PPV_ARGS(svgDevice.put()))) ||
      FAILED(svgDevice->CreateSvgDocument(stream.get(), {size.Width, size.Height}, document.put())))
    return nullptr;

  // BeginDraw does not initialize the pixels left untouched by a transparent SVG.
  target->Clear(D2D1::ColorF(D2D1::ColorF::Black, 0.0f));
  D2D1::Matrix3x2F originalTransform;
  target->GetTransform(&originalTransform);
  target->SetTransform(originalTransform * D2D1::Matrix3x2F::Translation(
      static_cast<float>(offset.x), static_cast<float>(offset.y)));
  svgDevice->DrawSvgDocument(document.get());
  target->SetTransform(originalTransform);
  return brush;
}

struct GuestSvgProvider : winrt::implements<GuestSvgProvider, comp::IUriImageProvider> {
  bool CanLoadImageUri(rn::IReactContext const&, winrt::Windows::Foundation::Uri const& uri) const {
    return uri.SchemeName() == SvgScheme;
  }

  winrt::Windows::Foundation::IAsyncOperation<comp::ImageResponse> GetImageResponseAsync(
      rn::IReactContext const&, comp::ImageSource const& source) const {
    const auto size = source.Size();
    const auto encoded = source.Uri().Path();
    if (!(size.Width > 0 && size.Width <= MaxSvgDimension && size.Height > 0 &&
          size.Height <= MaxSvgDimension) || encoded.empty() || encoded.size() > MaxEncodedSvgSize)
      co_return comp::ImageFailedResponse(L"Invalid Guest SVG size.");

    try {
      co_await winrt::resume_background();
      using winrt::Windows::Security::Cryptography::CryptographicBuffer;
      const auto buffer = CryptographicBuffer::DecodeFromBase64String(encoded);
      winrt::com_array<uint8_t> decoded;
      CryptographicBuffer::CopyToByteArray(buffer, decoded);
      co_return comp::Experimental::UriBrushFactoryImageResponse(
          [bytes = std::vector<uint8_t>(decoded.begin(), decoded.end()), size](
              rn::IReactContext const&, comp::Experimental::ICompositionContext const& context)
              -> comp::Experimental::IBrush {
            try {
              return DrawSvg(context, size, bytes);
            } catch (winrt::hresult_error const&) {
              return nullptr;
            }
          });
    } catch (winrt::hresult_error const& error) {
      co_return comp::ImageFailedResponse(error.message());
    }
  }
};
}

void RegisterGuestSvgProvider(rn::IReactPackageBuilder const& builder) {
  builder.as<rn::IReactPackageBuilderFabric>().AddUriImageProvider(winrt::make<GuestSvgProvider>());
}
}
