#include "pch.h"
#include "Transport.h"

#include <JSI/JsiApiContext.h>
#include <QuickJSSandboxJSI.h>

namespace actrium {
REACT_MODULE(ActriumRendererModule, L"ActriumRenderer")
struct ActriumRendererModule {
  REACT_INIT(Initialize)
  void Initialize(rn::ReactContext const& reactContext) noexcept {
    context = reactContext;
    Transport::Get().SetContext(reactContext);
  }

  REACT_SYNC_METHOD(installSandbox)
  bool installSandbox() noexcept {
    try {
      if (installed)
        return true;
      auto runtime = rn::TryGetOrCreateContextRuntime(context);
      if (runtime) {
        quickjs_sandbox::QuickJSSandboxModule::install(*runtime);
        installed = true;
      }
      return installed;
    } catch (...) {
      return false;
    }
  }

  REACT_METHOD(request)
  void request(std::string payload, rn::ReactPromise<std::string> promise) noexcept {
    try {
      Transport::Get().Request(payload, promise);
    } catch (std::exception const& error) {
      promise.Reject(error.what());
    } catch (winrt::hresult_error const& error) {
      promise.Reject(winrt::to_string(error.message()).c_str());
    }
  }

 private:
  rn::ReactContext context{nullptr};
  bool installed{};
};
}
