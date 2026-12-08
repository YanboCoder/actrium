#if ACTRIUM_CORE_BINDINGS
using uniffi.actrium_core;
#endif
#if ACTRIUM_RUNTIME_BINDINGS
using uniffi.actr;
#endif

namespace Actrium.Windows;

internal static class ActrOpenFailure
{
    public const string Unknown = "ACTR_OPEN_FAILED";
    public const string InvalidLink = "ACTR_LINK_INVALID";
    public const string RealmRetired = "ACTR_REALM_RETIRED";
    public const string InstanceNotFound = "ACTR_INSTANCE_NOT_FOUND";
    public const string RealmUnverified = "ACTR_REALM_UNVERIFIED";
    public const string InviteRequired = "ACTR_INVITE_REQUIRED";
    public const string InviteRealmMismatch = "ACTR_INVITE_REALM_MISMATCH";
    public const string AdmissionFailed = "ACTR_REALM_ADMISSION_FAILED";
    public const string PackageNotFound = "PACKAGE_NOT_FOUND";
    public const string InvalidPackage = "PACKAGE_INVALID";
    public const string DownloadFailed = "PACKAGE_DOWNLOAD_FAILED";
    public const string PackageTooLarge = "PACKAGE_TOO_LARGE";
    public const string SignatureInvalid = "PACKAGE_SIGNATURE_INVALID";
    public const string DigestMismatch = "PACKAGE_DIGEST_MISMATCH";
    public const string VerificationFailed = "FRONT_VERIFICATION_FAILED";
    public const string PublisherIdentityChanged = "PUBLISHER_IDENTITY_CHANGED";
    public const string PublisherUnverified = "PUBLISHER_UNVERIFIED";
    public const string StorageFailed = "ACTR_STORAGE_FAILED";
    public const string HostFeatureMissing = "ACTR_HOST_FEATURE_MISSING";
    public const string GuestStartFailed = "GUEST_START_FAILED";
    public const string GuestCrashed = "GUEST_ROOT_CRASHED";

    public static string Classify(Exception error, string fallback = Unknown)
    {
        for (Exception? cause = error; cause is not null; cause = cause.InnerException)
        {
            var code = cause switch
            {
                ActrOpenException classified => classified.Code,
                FileNotFoundException or DirectoryNotFoundException => PackageNotFound,
                HttpRequestException or TimeoutException or OperationCanceledException => DownloadFailed,
                PlatformNotSupportedException => HostFeatureMissing,
#if ACTRIUM_CORE_BINDINGS
                CoreException.UriSchemeInvalid or CoreException.UriDomainInvalid or CoreException.UriLabelInvalid
                    or CoreException.UriLegacyForm or CoreException.UriLocalRealmForeign => InvalidLink,
                CoreException.RealmRetired => RealmRetired,
                CoreException.AuthorityDescriptorInvalid or CoreException.RealmProfileInvalid => RealmUnverified,
                ActrPackageVerificationException.InvalidPackage => VerificationFailed,
                ActrPackageVerificationException.InvalidPublicKey or GuestLocalStorageException.InvalidPublisher => PublisherUnverified,
                GuestLocalStorageException.IdentityChanged => PublisherIdentityChanged,
                GuestLocalStorageException.DatabaseFailure => StorageFailed,
#endif
#if ACTRIUM_RUNTIME_BINDINGS
                RealmMembershipException.Rejected { code: "invite_used" } => "ACTR_INVITE_USED",
                RealmMembershipException.Rejected { code: "invite_expired" } => "ACTR_INVITE_EXPIRED",
                RealmMembershipException.Rejected { code: "invite_revoked" } => "ACTR_INVITE_REVOKED",
                RealmMembershipException.Rejected { code: "invite_realm_mismatch" } => InviteRealmMismatch,
                RealmMembershipException => AdmissionFailed,
#endif
                _ => null,
            };
            if (code is not null)
                return code;
        }
        return fallback;
    }

    public static string SafeAddress(string? address)
    {
        if (address is null || !ActrAddressInput.TryGetRestoreAddress(address, out var restorable))
            return string.Empty;

        return ActrAddressInput.IsActrInput(address) ? ActrAddressInput.GetPendingAddress(address) : restorable;
    }

    public static bool ShouldRestoreSession(string? code) =>
        code is not (InvalidLink or RealmRetired or InstanceNotFound);

    public static bool ShouldReplaceRunningApp(bool sameAddress, string code) =>
        !sameAddress || code == RealmRetired;
}

internal sealed class ActrOpenException(string code, string message, Exception? inner = null)
    : IOException(message, inner)
{
    public string Code { get; } = code;
}
