import AppKit
import SwiftUI

enum AppColors {
    static var tabSecondaryInteractiveHoverColor: Color {
        Color(nsColor: NSColor.secondaryLabelColor.withSystemEffect(.rollover))
    }
    static var tabPrimaryInteractiveHoverColor: Color {
        Color(nsColor: NSColor.labelColor.withSystemEffect(.rollover))
    }
    static var usesDarkAppearance: Bool {
        NSApp.effectiveAppearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
    }

    /// #242424 — the plate the window chrome, the overview canvas, the
    /// workspace surfaces behind tab content and the add-tab glyph share.
    private static var chromePlate: NSColor {
        NSColor(srgbRed: 36 / 255, green: 36 / 255, blue: 36 / 255, alpha: 1)
    }

    // Toolbar chrome plate. Light keeps the standard window background; dark
    // uses the #242424 plate the overview canvas shares, per design decision.
    static var contentBackground: NSColor {
        if usesDarkAppearance {
            return chromePlate
        }
        return .windowBackgroundColor
    }
    static var contentBackgroundColor: Color { Color(nsColor: contentBackground) }

    // Workspace surfaces: the plate behind tab content (renderer hosts, the
    // content view, the start page). Dark shares the chrome plate so the
    // surfaces revealed mid-transition match the window instead of flashing a
    // darker box.
    static var workspaceBackground: NSColor {
        if usesDarkAppearance {
            return chromePlate
        }
        return .textBackgroundColor
    }
    static var workspaceBackgroundColor: Color { Color(nsColor: workspaceBackground) }

    // Overview (card view) canvas: a touch deeper than white so the white
    // cards and the white search capsule read raised above it. Dark appearance
    // shares the chrome plate colour instead.
    static var overviewPageBackground: NSColor {
        if usesDarkAppearance {
            // #242424 — matches the dark chrome plate, per design decision.
            return chromePlate
        }
        // #F4F4F5 — light gray one step below pure white.
        return NSColor(srgbRed: 244 / 255, green: 244 / 255, blue: 245 / 255, alpha: 1)
    }
    static var overviewPageBackgroundColor: Color { Color(nsColor: overviewPageBackground) }

    // Search capsule on the overview canvas: white in light appearance; dark
    // appearance lifts a brighter plate instead of glare-y pure white.
    static var overviewSearchCapsuleBackgroundColor: Color {
        usesDarkAppearance ? Color.white.opacity(0.16) : Color.white
    }

    static var overviewCardBackground: NSColor {
        // White card plates in both appearances, per design decision.
        .white
    }

    // "+" glyph on the add-tab card: #242424 in both appearances, per design.
    static var overviewAddTabIcon: NSColor { chromePlate }
    static var overviewAddTabIconColor: Color { Color(nsColor: overviewAddTabIcon) }
    static var overviewCardBackgroundColor: Color { Color(nsColor: overviewCardBackground) }
    static var separator: NSColor { .separatorColor }
    static var separatorColor: Color { Color(nsColor: separator) }

    static var bodyBorder: NSColor {
        separator.withAlphaComponent(usesDarkAppearance ? 0.58 : 0.42)
    }

    // Ordinary tab seams reveal the live header material. Opaque plates are
    // reserved for the short interval when one tab overlaps another.
    static var windowChromeDragPlateColor: Color {
        Color(nsColor: NSColor(
            calibratedWhite: usesDarkAppearance ? 0.16 : 0.94, alpha: 0.96
        ))
    }

    static var windowChromeTabPlateColor: Color {
        if usesDarkAppearance {
            // Dark: the inactive Tab recedes into the #242424 chrome; the
            // active Tab is the lighter of the pair.
            return Color(nsColor: NSColor(calibratedWhite: 0.16, alpha: 1))
        }
        // #EBEBEC — opaque light plate so inactive Tabs stay solid over the
        // translucent Header material.
        return Color(nsColor: NSColor(
            srgbRed: 235 / 255, green: 235 / 255, blue: 236 / 255, alpha: 1
        ))
    }

    static var windowChromeActiveTabPlateColor: Color {
        Color(nsColor: NSColor(
            calibratedWhite: usesDarkAppearance ? 0.32 : 1, alpha: 1
        ))
    }

    static var addressEditingSurfaceColor: Color {
        usesDarkAppearance ? Color.white.opacity(0.10) : Color.white.opacity(0.56)
    }

    static var softenedAddressFocusAccentColor: Color {
        let chrome = NSColor(calibratedWhite: usesDarkAppearance ? 0.28 : 0.92, alpha: 1)
        return Color(nsColor: NSColor.controlAccentColor.blended(
            withFraction: 0.48, of: chrome
        ) ?? NSColor.controlAccentColor)
    }

    static var addressFocusInnerHighlightColor: Color {
        Color.white.opacity(usesDarkAppearance ? 0.12 : 0.48)
    }

    // Specular rim tracing the active Tab plate, top → bottom. The same
    // highlight reads far stronger against the darker plate, so dark appearance
    // keeps it at roughly a third of the light value.
    static var activeTabEdgeReflectionTopOpacity: Double {
        usesDarkAppearance ? 0.32 : 0.9
    }

    static var activeTabEdgeReflectionMidOpacity: Double {
        usesDarkAppearance ? 0.14 : 0.4
    }

    static var activeTabEdgeReflectionBottomOpacity: Double {
        usesDarkAppearance ? 0.03 : 0.08
    }

    static var nativeTabBackgroundHex: String {
        usesDarkAppearance ? "#242424" : "#ffffff"
    }
}
