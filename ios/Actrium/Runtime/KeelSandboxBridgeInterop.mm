/**
 * Installs the keel guest sandbox JSI bindings under the legacy bridge
 * architecture.
 *
 * The iOS app pins RCT_NEW_ARCH_ENABLED=0 (see ios/Podfile), so
 * -[RCTRootViewFactory jsExecutorFactoryForBridge:] takes the OldArch branch:
 * no runtime installer ever touches the JS runtime, so the sandbox global
 * (__JSCSandboxJSI) stays undefined and keel's DefaultProvider throws
 * "No sandbox engine available". The KeelSandboxNative TurboModule hooks
 * (RCTHost swizzle / installJSIBindingsWithRuntime:) only fire in bridgeless
 * mode and never run here.
 *
 * Swizzle the factory method to wrap the runtime installer: keep the stock
 * OldArch behavior (RuntimeScheduler binding) and additionally call
 * KeelSandboxNativeInstallWithTenantManager, which installs the sandbox JSI
 * into the freshly created runtime. Going through the executor factory (and
 * not, say, RCTTurboModuleManager interop) leaves legacy module resolution
 * untouched — interop changes RCTNetworking's callback queue and trips its
 * "sendData: must be called on request queue" assertion.
 *
 * New-architecture builds keep the original implementation.
 */

#import <objc/runtime.h>

#import <React/RCTBridge.h>
#import <React/RCTUtils.h>
#import <React/JSCExecutorFactory.h>
#import <React/RCTJSIExecutorRuntimeInstaller.h>
#import <React/RCTSurfacePresenterBridgeAdapter.h>

#import <react/renderer/runtimescheduler/RuntimeScheduler.h>
#import <react/renderer/runtimescheduler/RuntimeSchedulerBinding.h>
#import <react/renderer/runtimescheduler/RuntimeSchedulerCallInvoker.h>

#import <KeelSandboxNativeTurboModule.h>

namespace {

using FactoryFn = std::unique_ptr<facebook::react::JSExecutorFactory> (*)(id, SEL, RCTBridge *);
FactoryFn gOriginalFactory = nullptr;

std::unique_ptr<facebook::react::JSExecutorFactory> actriumLegacyJsExecutorFactory(RCTBridge *bridge) {
  auto runtimeScheduler =
      std::make_shared<facebook::react::RuntimeScheduler>(RCTRuntimeExecutorFromBridge(bridge));
  auto installSandbox = [runtimeScheduler](facebook::jsi::Runtime &runtime) {
    facebook::react::RuntimeSchedulerBinding::createAndInstallIfNeeded(runtime, runtimeScheduler);
    auto callInvoker =
        std::make_shared<facebook::react::RuntimeSchedulerCallInvoker>(runtimeScheduler);
    KeelSandboxNativeInstallWithTenantManager(&runtime, std::move(callInvoker));
  };
  return std::make_unique<facebook::react::JSCExecutorFactory>(
      facebook::react::RCTJSIExecutorRuntimeInstaller(std::move(installSandbox)));
}

std::unique_ptr<facebook::react::JSExecutorFactory> actriumJsExecutorFactoryForBridge(
    id self,
    SEL _cmd,
    RCTBridge *bridge) {
  if (RCTIsNewArchEnabled() || gOriginalFactory == nullptr) {
    return gOriginalFactory(self, _cmd, bridge);
  }
  return actriumLegacyJsExecutorFactory(bridge);
}

} // namespace

__attribute__((constructor))
static void actrium_install_legacy_sandbox_installer(void) {
  Class factoryClass = NSClassFromString(@"RCTRootViewFactory");
  if (!factoryClass) {
    return; // Not a React Native environment
  }
  SEL sel = @selector(jsExecutorFactoryForBridge:);
  Method method = class_getInstanceMethod(factoryClass, sel);
  if (!method) {
    NSLog(@"[Actrium] RCTRootViewFactory has no jsExecutorFactoryForBridge:; sandbox installer not installed");
    return;
  }
  gOriginalFactory = (FactoryFn)method_getImplementation(method);
  method_setImplementation(method, (IMP)actriumJsExecutorFactoryForBridge);
  NSLog(@"[Actrium] Installed legacy-arch keel sandbox runtime installer");
}
