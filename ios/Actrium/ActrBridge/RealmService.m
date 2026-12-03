#import <React/RCTBridgeModule.h>
#import <React/RCTEventEmitter.h>

@interface RCT_EXTERN_MODULE(RealmService, RCTEventEmitter)

RCT_EXTERN_METHOD(call:(NSString *)tabId
                  route:(NSString *)route
                  payloadBase64:(NSString *)payloadBase64
                  timeoutMs:(nonnull NSNumber *)timeoutMs
                  resolver:(RCTPromiseResolveBlock)resolve
                  rejecter:(RCTPromiseRejectBlock)reject)

RCT_EXTERN_METHOD(subscribeServiceEvents:(NSString *)tabId
                  events:(NSArray<NSString *> *)events
                  resolver:(RCTPromiseResolveBlock)resolve
                  rejecter:(RCTPromiseRejectBlock)reject)

RCT_EXTERN_METHOD(subscribeServiceStream:(NSString *)tabId
                  streamId:(NSString *)streamId
                  resolver:(RCTPromiseResolveBlock)resolve
                  rejecter:(RCTPromiseRejectBlock)reject)

RCT_EXTERN_METHOD(unsubscribeServiceEvents:(NSString *)tabId
                  subscriptionId:(NSString *)subscriptionId)

@end
