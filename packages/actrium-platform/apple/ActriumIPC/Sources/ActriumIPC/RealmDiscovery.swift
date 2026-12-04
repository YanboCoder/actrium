import Foundation

public struct RealmDiscoveryRequest: Codable, Sendable {
    public static let requestEvent = "com.actrium.realmDiscovery.request"
    public static let responseEvent = "com.actrium.realmDiscovery.response"
    public static let timeout: TimeInterval = 30
    public static let graphTimeout: TimeInterval = 60

    public enum Operation: Codable, Sendable {
        case listTabs
        case discover(sourceTabId: UUID, sourceBindingId: UUID)
    }

    public let id: UUID
    public let operation: Operation

    public init(id: UUID, operation: Operation) {
        self.id = id
        self.operation = operation
    }
}

public struct RealmDiscoveryTab: Codable, Sendable {
    public let tabId: UUID
    public let bindingId: UUID
    public let title: String
    public let realm: String

    public init(tabId: UUID, bindingId: UUID, title: String, realm: String) {
        self.tabId = tabId
        self.bindingId = bindingId
        self.title = title
        self.realm = realm
    }
}

public struct RealmDiscoverySnapshot: Codable, Equatable, Sendable {
    public let realm: String
    public let frontType: String
    public let frontId: String?
    public let serviceType: String
    public let serviceId: String?
    public let dependencies: [RealmDiscoveryDependency]

    public init(
        realm: String, frontType: String, frontId: String?,
        serviceType: String, serviceId: String?, dependencies: [RealmDiscoveryDependency]
    ) {
        self.realm = realm
        self.frontType = frontType
        self.frontId = frontId
        self.serviceType = serviceType
        self.serviceId = serviceId
        self.dependencies = dependencies
    }
}

public struct RealmDiscoveryDependency: Codable, Equatable, Sendable {
    public let alias: String
    public let actrType: String
    public let actrId: String?
    public let errorMessage: String?

    public init(alias: String, actrType: String, actrId: String?, errorMessage: String?) {
        self.alias = alias
        self.actrType = actrType
        self.actrId = actrId
        self.errorMessage = errorMessage
    }
}

public enum RealmDiscoveryProgress: Codable, Equatable, Sendable {
    case profile(RealmDiscoverySnapshot)
    case connected(frontId: String, serviceId: String)
    case dependencies([RealmDiscoveryDependency])
}

public struct RealmDiscoveryReply: Codable, Sendable {
    public enum Payload: Codable, Sendable {
        case tabs([RealmDiscoveryTab])
        case progress(RealmDiscoveryProgress)
        case snapshot(RealmDiscoverySnapshot)
        case failure(RealmServiceFailure)
    }

    public let id: UUID
    public let payload: Payload

    public init(id: UUID, payload: Payload) {
        self.id = id
        self.payload = payload
    }
}
