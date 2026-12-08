#pragma once

#include <NativeModules.h>
#include <winrt/Windows.Data.Json.h>
#include <mutex>
#include <unordered_map>

namespace actrium {
namespace json = winrt::Windows::Data::Json;
namespace rn = winrt::Microsoft::ReactNative;

class Transport {
 public:
  static Transport& Get();
  json::JsonObject Read();
  void Send(json::JsonObject const& message);
  void Request(std::string const& payload, rn::ReactPromise<std::string> const& promise);
  void Complete(json::JsonObject const& message);
  void SetContext(rn::ReactContext const& context);
  void Emit(json::JsonObject const& message);
  void CloseView(winrt::hstring const& view);
  void FailPending();

 private:
  struct Pending {
    std::wstring view;
    rn::ReactPromise<std::string> promise;
  };
  std::mutex output;
  std::mutex requests;
  rn::ReactContext eventContext{nullptr};
  std::unordered_map<std::wstring, Pending> pending;
  uint64_t nextRequest{};
};

void Put(json::JsonObject const& message, std::wstring_view name, winrt::hstring const& value);
}
