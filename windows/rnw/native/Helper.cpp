#include "pch.h"
#include "GuestSvgProvider.h"
#include "Transport.h"

#include <memory>
#include <stdexcept>
#include <thread>
#include <winrt/Microsoft.UI.Input.h>
#include <winrt/Microsoft.UI.Interop.h>

namespace actrium {
namespace composition = winrt::Microsoft::UI::Composition;
namespace content = winrt::Microsoft::UI::Content;
namespace dispatch = winrt::Microsoft::UI::Dispatching;
namespace input = winrt::Microsoft::UI::Input;

namespace {
constexpr wchar_t ViewClass[] = L"Actrium.Rnw.View";

void WriteValue(rn::IJSValueWriter const& writer, json::IJsonValue const& value) {
  switch (value.ValueType()) {
    case json::JsonValueType::Null: writer.WriteNull(); break;
    case json::JsonValueType::Boolean: writer.WriteBoolean(value.GetBoolean()); break;
    case json::JsonValueType::Number: writer.WriteDouble(value.GetNumber()); break;
    case json::JsonValueType::String: writer.WriteString(value.GetString()); break;
    case json::JsonValueType::Object:
      writer.WriteObjectBegin();
      for (auto const& item : value.GetObject()) {
        writer.WritePropertyName(item.Key());
        WriteValue(writer, item.Value());
      }
      writer.WriteObjectEnd();
      break;
    case json::JsonValueType::Array:
      writer.WriteArrayBegin();
      for (auto const& item : value.GetArray())
        WriteValue(writer, item);
      writer.WriteArrayEnd();
      break;
  }
}

class View {
 public:
  ~View() {
    if (pointerSource && pointerPressed.value)
      pointerSource.PointerPressed(pointerPressed);
    if (island)
      island.ReactViewHost(nullptr);
    if (bridge)
      bridge.Close();
    if (window)
      DestroyWindow(window);
  }

  static void RegisterWindowClass() {
    WNDCLASSW type{};
    type.lpfnWndProc = WindowProc;
    type.hInstance = GetModuleHandleW(nullptr);
    type.hCursor = LoadCursorW(nullptr, IDC_ARROW);
    type.lpszClassName = ViewClass;
    if (!::RegisterClassW(&type))
      winrt::throw_last_error();
  }

  void Attach(HWND parent, rn::IReactViewHost const& viewHost, composition::Compositor const& compositor) {
    RECT client{};
    if (!GetClientRect(parent, &client))
      winrt::throw_last_error();
    window = CreateWindowExW(0, ViewClass, L"", WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                            0, 0, client.right, client.bottom, nullptr, nullptr, GetModuleHandleW(nullptr), this);
    if (!window)
      winrt::throw_last_error();
    island = rn::ReactNativeIsland(compositor);
    bridge = content::DesktopChildSiteBridge::Create(
        compositor, winrt::Microsoft::UI::GetWindowIdFromWindow(window));
    bridge.Connect(island.Island());
    bridge.ResizePolicy(content::ContentSizePolicy::ResizeContentToParentWindow);
    // Transfer keyboard focus before RNW selects the clicked control.
    pointerSource = input::InputPointerSource::GetForIsland(island.Island());
    pointerPressed = pointerSource.PointerPressed(
        [this](auto const&, input::PointerEventArgs const& args) {
          if (args.CurrentPoint().Properties().PointerUpdateKind() == input::PointerUpdateKind::LeftButtonPressed)
            Focus();
        });
    island.ReactViewHost(viewHost);
    Layout();
    bridge.Show();
    SetWindowLongW(window, GWL_STYLE, (GetWindowLongW(window, GWL_STYLE) & ~WS_POPUP) | WS_CHILD | WS_TABSTOP);
    SetLastError(ERROR_SUCCESS);
    if (!SetParent(window, parent) && GetLastError() != ERROR_SUCCESS)
      winrt::throw_last_error();
    Resize(client.right, client.bottom);
  }

  void Resize(int width, int height) const {
    if (!SetWindowPos(window, nullptr, 0, 0, width, height, SWP_NOZORDER | SWP_NOACTIVATE))
      winrt::throw_last_error();
  }

  void Show(bool visible) const {
    ShowWindow(window, visible ? SW_SHOWNOACTIVATE : SW_HIDE);
  }

  void Focus() const {
    if (!input::InputFocusController::GetForIsland(island.Island()).HasFocus())
      SetFocus(winrt::Microsoft::UI::GetWindowFromWindowId(bridge.WindowId()));
  }

  void RestoreFocus() const {
    (void)island.NavigateFocus(rn::FocusNavigationRequest(rn::FocusNavigationReason::Restore));
    Focus();
  }

  HWND Handle() const { return window; }

 private:
  static LRESULT CALLBACK WindowProc(HWND hwnd, UINT message, WPARAM wParam, LPARAM lParam) {
    if (message == WM_NCCREATE) {
      auto create = reinterpret_cast<CREATESTRUCTW*>(lParam);
      SetWindowLongPtrW(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(create->lpCreateParams));
    }
    if (message == WM_SIZE || message == WM_DPICHANGED_AFTERPARENT) {
      auto view = reinterpret_cast<View*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
      if (view)
        view->Layout();
    }
    if (message == WM_NCDESTROY) {
      if (auto view = reinterpret_cast<View*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA)))
        view->window = nullptr;
      SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    }
    return DefWindowProcW(hwnd, message, wParam, lParam);
  }

  void Layout() const {
    if (!island)
      return;
    RECT client{};
    if (GetClientRect(window, &client)) {
      auto scale = GetDpiForWindow(window) / 96.0f;
      island.ScaleFactor(scale);
      rn::LayoutConstraints constraints;
      constraints.LayoutDirection = rn::LayoutDirection::Undefined;
      constraints.MinimumSize = constraints.MaximumSize =
          {static_cast<float>(client.right) / scale, static_cast<float>(client.bottom) / scale};
      island.Arrange(constraints, {0, 0});
    }
  }

  HWND window{};
  rn::ReactNativeIsland island{nullptr};
  content::DesktopChildSiteBridge bridge{nullptr};
  input::InputPointerSource pointerSource{nullptr};
  winrt::event_token pointerPressed{};
};

struct PackageProvider : winrt::implements<PackageProvider, rn::IReactPackageProvider> {
  void CreatePackage(rn::IReactPackageBuilder const& builder) noexcept {
    AddAttributedModules(builder, true);
    RegisterGuestSvgProvider(builder);
  }
};

class Renderer {
 public:
  Renderer(composition::Compositor const& rootCompositor, HWND bootstrap)
      : compositor(rootCompositor) {
    View::RegisterWindowClass();
    auto settings = host.InstanceSettings();
    auto modulePath = std::wstring(32768, L'\0');
    auto length = GetModuleFileNameW(nullptr, modulePath.data(), static_cast<DWORD>(modulePath.size()));
    if (!length || length == modulePath.size())
      winrt::throw_last_error();
    modulePath.resize(length);
    auto bundle = L"file://" + modulePath.substr(0, modulePath.find_last_of(L"\\/")) + L"\\Bundle\\";
    settings.BundleRootPath(winrt::hstring(bundle));
    settings.JavaScriptBundleFile(L"actrium.windows");
    settings.UseFastRefresh(false);
    settings.UseDeveloperSupport(false);
    settings.PackageProviders().Append(winrt::make<PackageProvider>());
    settings.Properties().Set(rn::ReactDispatcherHelper::UIDispatcherProperty(), rn::ReactDispatcherHelper::UIThreadDispatcher());
    rn::ReactCoreInjection::SetTopLevelWindowId(settings.Properties(), reinterpret_cast<uint64_t>(bootstrap));
    rn::Composition::CompositionUIService::SetCompositor(settings, compositor);
    host.ReloadInstance();
  }

  void Handle(json::JsonObject const& packet) {
    auto type = packet.GetNamedString(L"type");
    auto id = packet.GetNamedString(L"view");
    auto result = json::JsonObject();
    if (type == L"open") {
      auto data = packet.GetNamedObject(L"data");
      if (views.contains(std::wstring(id)))
        throw std::runtime_error("The ACTR view already exists.");
      auto props = data.GetNamedObject(L"props");
      rn::ReactViewOptions options;
      options.ComponentName(L"RuntimeApp");
      options.InitialProps([props](rn::IJSValueWriter const& writer) {
        WriteValue(writer, props);
      });
      views.emplace(std::wstring(id), GuestView{rn::ReactCoreInjection::MakeViewHost(host, options), nullptr});
    } else if (type == L"attach") {
      auto data = packet.GetNamedObject(L"data");
      auto found = views.find(std::wstring(id));
      if (found == views.end() || found->second.surface)
        throw std::runtime_error("The ACTR view is missing or already attached.");
      auto parent = reinterpret_cast<HWND>(std::stoull(std::wstring(data.GetNamedString(L"parent"))));
      DWORD owner{};
      GetWindowThreadProcessId(parent, &owner);
      if (!owner || owner != static_cast<DWORD>(data.GetNamedNumber(L"owner")))
        throw std::runtime_error("The ACTR view parent does not belong to the Host.");
      auto surface = std::make_unique<View>();
      surface->Attach(parent, found->second.host, compositor);
      Put(result, L"hwnd", winrt::hstring(std::to_wstring(reinterpret_cast<uintptr_t>(surface->Handle()))));
      found->second.surface = std::move(surface);
    } else if (type == L"detach") {
      if (auto view = views.find(std::wstring(id)); view != views.end())
        view->second.surface.reset();
    } else if (type == L"close") {
      Transport::Get().CloseView(id);
      views.erase(std::wstring(id));
    } else if (auto view = views.find(std::wstring(id)); view != views.end() && view->second.surface) {
      if (type == L"show")
        view->second.surface->Show(packet.GetNamedObject(L"data").GetNamedBoolean(L"visible"));
      else if (type == L"size") {
        auto data = packet.GetNamedObject(L"data");
        view->second.surface->Resize(static_cast<int>(data.GetNamedNumber(L"width")), static_cast<int>(data.GetNamedNumber(L"height")));
      } else if (type == L"focus")
        view->second.surface->RestoreFocus();
    }
    Reply(packet, result);
  }

  void Shutdown() {
    views.clear();
    auto unload = host.UnloadInstance();
    unload.Completed([dispatcher = dispatch::DispatcherQueue::GetForCurrentThread()](auto, auto) {
      dispatcher.TryEnqueue([] { PostQuitMessage(0); });
    });
  }

  static void Reply(json::JsonObject const& packet, json::IJsonValue const& result, winrt::hstring const& error = L"") {
    auto request = packet.GetNamedString(L"id", L"");
    if (request.empty())
      return;
    json::JsonObject message;
    Put(message, L"type", L"reply");
    Put(message, L"id", request);
    if (error.empty())
      message.SetNamedValue(L"result", result);
    else
      Put(message, L"error", error);
    Transport::Get().Send(message);
  }

 private:
  struct GuestView {
    rn::IReactViewHost host;
    std::unique_ptr<View> surface;
  };
  rn::ReactNativeHost host;
  composition::Compositor compositor;
  std::unordered_map<std::wstring, GuestView> views;
};
}

int Run() {
  winrt::init_apartment(winrt::apartment_type::single_threaded);
  SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
  auto controller = dispatch::DispatcherQueueController::CreateOnCurrentThread();
  auto dispatcher = controller.DispatcherQueue();
  composition::Compositor compositor;
  auto bootstrap = winrt::Microsoft::UI::Windowing::AppWindow::Create();
  Renderer renderer(compositor, winrt::Microsoft::UI::GetWindowFromWindowId(bootstrap.Id()));
  std::thread reader([&renderer, dispatcher] {
    try {
      while (auto packet = Transport::Get().Read()) {
        auto type = packet.GetNamedString(L"type");
        if (type == L"reply") {
          Transport::Get().Complete(packet);
          continue;
        }
        if (type == L"event") {
          Transport::Get().Emit(packet);
          continue;
        }
        if (!dispatcher.TryEnqueue([&renderer, packet] {
              try {
                renderer.Handle(packet);
              } catch (winrt::hresult_error const& error) {
                Renderer::Reply(packet, json::JsonValue::CreateNullValue(), error.message());
              } catch (std::exception const& error) {
                Renderer::Reply(packet, json::JsonValue::CreateNullValue(), winrt::to_hstring(error.what()));
              }
            }))
          break;
      }
    } catch (...) {
      // EOF and invalid frames both end the process's connection.
    }
    Transport::Get().FailPending();
    dispatcher.TryEnqueue([&renderer] { renderer.Shutdown(); });
  });
  dispatcher.RunEventLoop();
  CancelSynchronousIo(reader.native_handle());
  reader.join();
  bootstrap.Destroy();
  controller.ShutdownQueue();
  return 0;
}
}

int WINAPI WinMain(HINSTANCE, HINSTANCE, PSTR, int) {
  try {
    return actrium::Run();
  } catch (...) {
    return 1;
  }
}
