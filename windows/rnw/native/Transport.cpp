#include "pch.h"
#include "Transport.h"

#include <stdexcept>
#include <string>
#include <vector>

namespace actrium {
namespace {
constexpr uint32_t MaximumMessageBytes = 128 * 1024 * 1024;

bool ReadExact(HANDLE pipe, void* buffer, uint32_t size) {
  auto cursor = static_cast<char*>(buffer);
  for (uint32_t total = 0; total < size;) {
    DWORD count{};
    if (!ReadFile(pipe, cursor + total, size - total, &count, nullptr) || count == 0) {
      if (total != 0)
        throw std::runtime_error("The ACTR renderer pipe closed mid-frame.");
      return false;
    }
    total += count;
  }
  return true;
}

void WriteExact(HANDLE pipe, void const* buffer, uint32_t size) {
  auto cursor = static_cast<char const*>(buffer);
  for (uint32_t total = 0; total < size;) {
    DWORD count{};
    if (!WriteFile(pipe, cursor + total, size - total, &count, nullptr) || count == 0)
      throw std::runtime_error("The ACTR renderer pipe could not write a frame.");
    total += count;
  }
}
}

Transport& Transport::Get() {
  static Transport transport;
  return transport;
}

json::JsonObject Transport::Read() {
  auto pipe = GetStdHandle(STD_INPUT_HANDLE);
  uint32_t size{};
  if (!ReadExact(pipe, &size, sizeof(size)))
    return nullptr;
  if (size == 0 || size > MaximumMessageBytes)
    throw std::runtime_error("The ACTR renderer frame has an invalid length.");
  std::string data(size, '\0');
  if (!ReadExact(pipe, data.data(), size))
    throw std::runtime_error("The ACTR renderer pipe closed before the frame body.");
  return json::JsonObject::Parse(winrt::to_hstring(data));
}

void Transport::Send(json::JsonObject const& message) {
  auto data = winrt::to_string(message.Stringify());
  if (data.empty() || data.size() > MaximumMessageBytes)
    throw std::runtime_error("The ACTR renderer frame has an invalid length.");
  auto pipe = GetStdHandle(STD_OUTPUT_HANDLE);
  auto size = static_cast<uint32_t>(data.size());
  std::lock_guard guard(output);
  WriteExact(pipe, &size, sizeof(size));
  WriteExact(pipe, data.data(), size);
}

void Transport::Request(std::string const& payload, rn::ReactPromise<std::string> const& promise) {
  auto message = json::JsonObject::Parse(winrt::to_hstring(payload));
  auto view = message.GetNamedString(L"view");
  std::wstring id;
  {
    std::lock_guard guard(requests);
    if (pending.size() >= 128)
      throw std::runtime_error("The renderer has too many pending Host requests.");
    id = std::to_wstring(++nextRequest);
    pending.emplace(id, Pending{std::wstring(view), promise});
  }
  try {
    Put(message, L"type", L"request");
    Put(message, L"id", winrt::hstring(id));
    Send(message);
  } catch (...) {
    std::lock_guard guard(requests);
    pending.erase(id);
    throw;
  }
}

void Transport::Complete(json::JsonObject const& message) {
  auto id = message.GetNamedString(L"id");
  decltype(pending)::node_type request;
  {
    std::lock_guard guard(requests);
    request = pending.extract(std::wstring(id));
  }
  if (!request)
    return;
  auto error = message.GetNamedString(L"error", L"");
  if (!error.empty())
    request.mapped().promise.Reject(winrt::to_string(error).c_str());
  else
    request.mapped().promise.Resolve(winrt::to_string(message.GetNamedValue(L"result").Stringify()));
}

void Transport::SetContext(rn::ReactContext const& context) {
  std::lock_guard guard(requests);
  eventContext = context;
}

void Transport::Emit(json::JsonObject const& message) {
  rn::ReactContext context{nullptr};
  {
    std::lock_guard guard(requests);
    context = eventContext;
  }
  if (context)
    context.EmitJSEvent(L"RCTDeviceEventEmitter", L"actriumWindowsEvent", message.Stringify());
}

void Transport::CloseView(winrt::hstring const& view) {
  std::lock_guard guard(requests);
  for (auto item = pending.begin(); item != pending.end();) {
    if (std::wstring_view(item->second.view) == view) {
      item->second.promise.Reject("The ACTR view has closed.");
      item = pending.erase(item);
    } else {
      ++item;
    }
  }
}

void Transport::FailPending() {
  std::lock_guard guard(requests);
  for (auto& [id, request] : pending)
    request.promise.Reject("The ACTR Host connection closed.");
  pending.clear();
}

void Put(json::JsonObject const& message, std::wstring_view name, winrt::hstring const& value) {
  message.SetNamedValue(winrt::hstring(name), json::JsonValue::CreateStringValue(value));
}
}
