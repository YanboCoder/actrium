const fs = require('fs');
const path = require('path');

const packageRoot = path.join(__dirname, '..', 'node_modules', 'react-native-macos');
const runtimePropsOnly = process.argv.includes('--runtime-props-only');

function patchFile(relativePath, patcher, required = false) {
  const filePath = path.join(packageRoot, relativePath);
  if (!fs.existsSync(filePath)) {
    if (required) throw new Error(`Missing React Native macOS source: ${filePath}`);
    return;
  }

  const before = fs.readFileSync(filePath, 'utf8');
  const after = patcher(before);
  if (after !== before) {
    fs.writeFileSync(filePath, after);
  }
}

function replaceRequired(source, anchor, replacement) {
  if (source.includes(replacement)) return source;
  if (source.split(anchor).length !== 2) {
    throw new Error(`Unrecognized React Native macOS patch location: ${anchor}`);
  }
  return source.replace(anchor, replacement);
}

function insertBefore(source, anchor, addition) {
  return replaceRequired(source, anchor, addition + anchor);
}

// RuntimeApp surface props can contain browsing history and bookmarks.
patchFile('Libraries/ReactNative/AppRegistryImpl.js', (source) => {
  const logGuard = "if (appKey !== 'LogBox') {";
  const redactedGuard = "if (appKey !== 'LogBox' && appKey !== 'RuntimeApp') {";
  const unpatched = source.split(logGuard).length - 1;
  const patched = source.split(redactedGuard).length - 1;
  if (unpatched + patched !== 2) {
    throw new Error('React Native macOS AppRegistry logging changed. Update the RuntimeApp props redaction.');
  }
  return source.replaceAll(logGuard, redactedGuard);
}, runtimePropsOnly);

patchFile('Libraries/Components/ScrollView/ScrollViewNativeComponent.js', (source) =>
  insertBefore(source, '          alwaysBounceHorizontal: true,\n',
    "          ...(Platform.OS === 'macos' && { actriumScrollToEndOnLayout: true }),\n"),
  true,
);

patchFile('Libraries/Components/ScrollView/ScrollViewNativeComponentType.js', (source) =>
  insertBefore(source, '  scrollEventThrottle?: ?number,\n', '  actriumScrollToEndOnLayout?: ?boolean,\n'),
  true,
);

if (runtimePropsOnly) process.exit(0);

patchFile('ReactCommon/hermes/executor/HermesExecutorFactory.cpp', (source) => {
  if (source.includes('#include <thread>')) {
    return source;
  }
  return source.replace(
    '#include "HermesExecutorFactory.h"\n',
    '#include "HermesExecutorFactory.h"\n\n#include <thread>\n',
  );
});

patchFile('ReactCommon/react/runtime/hermes/HermesInstance.cpp', (source) => {
  if (source.includes('#if !TARGET_OS_OSX')) {
    return source.replace('    #if !TARGET_OS_OSX', '#if !TARGET_OS_OSX');
  }
  return source.replace(
    '  void unstable_initializeOnJsThread() override {\n    runtime_->registerForProfiling();\n  }\n',
    '  void unstable_initializeOnJsThread() override {\n#if !TARGET_OS_OSX\n    runtime_->registerForProfiling();\n#endif\n  }\n',
  );
});

patchFile('scripts/codegen/generate-artifacts-executor/utils.js', (source) =>
  source.replace(
    'if (dependency === REACT_NATIVE) {',
    "if (dependency === REACT_NATIVE || dependency === 'react-native') {",
  ),
);

const scrollProps = 'ReactCommon/react/renderer/components/scrollview/BaseScrollViewProps';
patchFile(`${scrollProps}.h`, (source) =>
  insertBefore(source, '  Float scrollEventThrottle{};\n', '  bool actriumScrollToEndOnLayout{};\n'),
  true,
);

patchFile(`${scrollProps}.cpp`, (source) => {
  source = insertBefore(source, '      scrollEventThrottle(\n', [
    '      actriumScrollToEndOnLayout(',
    '          ReactNativeFeatureFlags::enableCppPropsIteratorSetter()',
    '              ? sourceProps.actriumScrollToEndOnLayout',
    '              : convertRawProp(',
    '                    context,',
    '                    rawProps,',
    '                    "actriumScrollToEndOnLayout",',
    '                    sourceProps.actriumScrollToEndOnLayout,',
    '                    false)),',
    '',
  ].join('\n'));
  return insertBefore(source, '    RAW_SET_PROP_SWITCH_CASE_BASIC(scrollEventThrottle);\n',
    '    RAW_SET_PROP_SWITCH_CASE_BASIC(actriumScrollToEndOnLayout);\n');
}, true);

patchFile('React/Fabric/Mounting/ComponentViews/ScrollView/RCTScrollViewComponentView.mm', (source) => {
  const flexible =
    '    _containerView.autoresizingMask = UIViewAutoresizingFlexibleWidth | UIViewAutoresizingFlexibleHeight;';
  const fixed = [
    '    // Fabric sets the document size before laying out the viewport.',
    '    // Keep AppKit from adding the viewport size to the scrollable content.',
    '    _containerView.autoresizingMask = NSViewNotSizable;',
  ].join('\n');

  // macOS delivers NSClipView bounds changes through RCTUIScrollViewDelegate.
  // Fabric needs the same callback as iOS to update the shadow tree's contentOffset.
  const register = '    [self.scrollViewDelegateSplitter addDelegate:self];';
  const edits = [
    [flexible, fixed],
    ['#if !TARGET_OS_OSX // [macOS]\n    UIScrollViewDelegate,\n#endif // [macOS]', '    RCTUIScrollViewDelegate,'],
    [`#if !TARGET_OS_OSX // [macOS]\n${register}\n#endif // [macOS]\n#if TARGET_OS_IOS`, `${register}\n#if TARGET_OS_IOS`],
  ];
  for (const [before, after] of edits) {
    const segments = source.split(before);
    const unpatched = segments.length - 1;
    // The replacement can be contained inside its guarded original.
    const patched = segments.reduce((count, segment) => count + segment.split(after).length - 1, 0);
    if (unpatched === 1 && patched === 0) {
      source = source.replace(before, after);
    } else if (unpatched !== 0 || patched !== 1) {
      throw new Error(`Unrecognized macOS Fabric ScrollView source while applying:\n${after}`);
    }
  }
  return patchNativeEndFollowing(source);
});

function patchNativeEndFollowing(source) {
  source = insertBefore(source, '- (void)updateLayoutMetrics:(const LayoutMetrics &)layoutMetrics\n', [
    '#if TARGET_OS_OSX',
    '- (BOOL)_actriumShouldFollowEnd',
    '{',
    '  const auto &props = static_cast<const ScrollViewProps &>(*_props);',
    '  NSClipView *clip = _scrollView.contentView;',
    '  if (!props.actriumScrollToEndOnLayout || !props.scrollEnabled || props.horizontal || NSHeight(clip.bounds) <= 0) {',
    '    return NO;',
    '  }',
    '  const CGFloat remaining = NSMaxY(clip.documentRect) - NSMaxY(clip.bounds);',
    '  return remaining < 40.0;',
    '}',
    '',
    '- (void)_actriumFollowEnd',
    '{',
    '  NSClipView *clip = _scrollView.contentView;',
    '  NSRect bounds = clip.bounds;',
    '  bounds.origin.y = NSMaxY(clip.documentRect) - NSHeight(bounds);',
    '  NSPoint offset = [clip constrainBoundsRect:bounds].origin;',
    '  if (!NSEqualPoints(clip.bounds.origin, offset)) {',
    '    [clip scrollToPoint:offset];',
    '    [_scrollView reflectScrolledClipView:clip];',
    '  }',
    '}',
    '#endif',
    '',
    '',
  ].join('\n'));
  return patchNativeEndFollowingLayout(patchNativeEndFollowingContent(source));
}

function patchNativeEndFollowingContent(source) {
  source = insertBefore(source, '  _contentSize = contentSize;\n',
    '#if TARGET_OS_OSX\n  const BOOL followEnd = oldState && [self _actriumShouldFollowEnd];\n#endif\n');
  const end = '  [self _preserveContentOffsetIfNeededWithBlock:^{\n    self->_scrollView.contentSize = contentSize;\n  }];\n';
  const layout = [
    '#if TARGET_OS_OSX',
    '  if (followEnd) {',
    '    [self _actriumFollowEnd];',
    '  }',
    '#endif',
    '',
  ].join('\n');
  return replaceRequired(source, `${end}}\n`, `${end}${layout}}\n`);
}

function patchNativeEndFollowingLayout(source) {
  const update = '  [super updateLayoutMetrics:layoutMetrics oldLayoutMetrics:oldLayoutMetrics];\n';
  const before = [
    '#if TARGET_OS_OSX',
    '  const BOOL followEnd = oldLayoutMetrics.frame.size.height != layoutMetrics.frame.size.height &&',
    '      [self _actriumShouldFollowEnd];',
    '#endif',
    '',
  ].join('\n');
  const after = '#if TARGET_OS_OSX\n  if (followEnd) {\n    [self _actriumFollowEnd];\n  }\n#endif\n';
  return replaceRequired(source, update, `${before}${update}${after}`);
}

const aliasPath = path.join(
  packageRoot,
  'src',
  'private',
  'inspector',
  'getInspectorDataForViewAtPoint.js',
);
const sourcePath = path.join(
  packageRoot,
  'src',
  'private',
  'devsupport',
  'devmenu',
  'elementinspector',
  'getInspectorDataForViewAtPoint.js',
);

if (fs.existsSync(sourcePath)) {
  fs.mkdirSync(path.dirname(aliasPath), { recursive: true });
  fs.writeFileSync(
    aliasPath,
    "export {default} from '../devsupport/devmenu/elementinspector/getInspectorDataForViewAtPoint';\n",
  );
}
