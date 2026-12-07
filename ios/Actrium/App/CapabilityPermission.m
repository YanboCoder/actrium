#import <React/RCTBridgeModule.h>

@interface RCT_EXTERN_MODULE(CapabilityPermission, NSObject)

RCT_EXTERN_METHOD(requestGrant:(NSString *)tabId
                  capability:(NSString *)capability)

@end
