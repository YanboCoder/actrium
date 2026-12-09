import React, { useContext, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Text } from 'react-native';
import '@goaskaway/supramark-d2-native-rn';
import '@goaskaway/supramark-markdown-native-rn';
import '@goaskaway/supramark-mermaid-native-rn';
import '@goaskaway/supramark-plantuml-native-rn';
import { parse } from '@goaskaway/supramark-core/rn';
import { Supramark as SupramarkRenderer } from '@goaskaway/supramark-rn';
import structuredClone from '@ungap/structured-clone';
import { InitialScrollContent } from 'keel/host/preset';
import { DocumentSelectionContext } from './DocumentSelectionSurface';
import { renderWeatherCard } from './guest-weather-card';

// Vega-Lite requires structuredClone when its module is first loaded.
globalThis.structuredClone ??= structuredClone;

const config = { features: [{ id: '@supramark/feature-math', enabled: true }] };
const diagramEngines = new Set([
  'echarts', 'vega', 'vega-lite', 'chart', 'chartjs', 'dot', 'graphviz',
  'd2', 'mermaid',
]);
const containerRenderers = { weather: renderWeatherCard };

// The native PlantUML entry point can access host files during preprocessing
// and image layout. Render plain declarations and relationships and leave the
// full language as source until the adapter provides an isolated mode.
const plantumlDeclaration = /^(?:participant|actr|boundary|control|entity|database|collections|queue|class|interface|component|abstract class|enum) (?:[\p{L}\p{N}_]+|"[\p{L}\p{N} _.-]+")(?: as [\p{L}\p{N}_]+)?$/u;
const plantumlRelation = /^[\p{L}\p{N}_]+\s*(?:<?[-.]+>{0,2}|<\|[-.]+|[-.]+\|>|[o*]--|--[o*])\s*[\p{L}\p{N}_]+$/u;
const plantumlLabel = /^[\p{L}\p{M}\p{N} .,!?_()-]+$/u;

function isPlainPlantumlRelation(statement) {
  const colon = statement.indexOf(':');
  if (colon === -1) return plantumlRelation.test(statement);
  return plantumlRelation.test(statement.slice(0, colon).trimEnd())
    && plantumlLabel.test(statement.slice(colon + 1).trimStart());
}

function canRenderDiagram(node) {
  if (node.engine !== 'plantuml') return diagramEngines.has(node.engine);
  return node.code.split(/\r?\n/).every((line) => {
    const statement = line.trim();
    return !statement || statement === '@startuml' || statement === '@enduml'
      || plantumlDeclaration.test(statement) || isPlainPlantumlRelation(statement);
  });
}

function displayNodes(node) {
  const children = node.children?.flatMap(displayNodes);
  switch (node.type) {
    case 'link':
      return children ?? [];
    case 'container':
      return node.name === 'weather' ? [node] : children ?? [];
    case 'image':
      return [{ type: 'text', value: node.alt ?? '' }];
    case 'diagram':
      return canRenderDiagram(node) ? [node] : [{ type: 'code', value: node.code }];
    default:
      return [children ? { ...node, children } : node];
  }
}

function errorDocument(text) {
  return {
    type: 'root', ast_version: 2, diagnostics: [],
    children: [{ type: 'paragraph', children: [{ type: 'text', value: text }] }],
  };
}

function useMarkdownSelection(rendererKey) {
  const surface = useContext(DocumentSelectionContext);
  // Appended revisions share a mounted renderer and its selection handle.
  const selection = useMemo(() => {
    let handle = null;
    return {
      enabled: true,
      toolbar: false,
      onHandleReady(next) {
        if (handle) surface?.update(handle, false);
        handle = next;
      },
      onSelectionChange(range) {
        if (handle) surface?.update(handle, range != null && (
          range.anchor.unitId !== range.focus.unitId || range.anchor.offset !== range.focus.offset
        ));
      },
    };
  }, [surface, rendererKey]);
  useLayoutEffect(() => () => selection.onHandleReady(null), [selection]);
  return selection;
}

async function parseMarkdownRevisions(worker, setResult) {
  worker.running = true;
  for (let markdown = worker.latest; markdown !== null; markdown = worker.latest) {
    try {
      const ast = displayNodes(await parse(markdown, { config }))[0];
      if (worker.latest?.startsWith(markdown)) {
        setResult({ document: { markdown, ast }, failedMarkdown: null });
      }
    } catch {
      if (worker.latest === markdown) {
        setResult((previous) => ({ ...previous, failedMarkdown: markdown }));
      }
    }
    if (worker.latest === markdown) break;
  }
  worker.running = false;
}

function useParsedMarkdown(markdown, error) {
  const [result, setResult] = useState({ document: null, failedMarkdown: null });
  const ref = useRef(null);
  useEffect(() => () => {
    if (ref.current) ref.current.latest = null;
    ref.current = null;
  }, []);
  useEffect(() => {
    if (error) return;
    let worker = ref.current;
    if (!worker || (worker.running && !markdown.startsWith(worker.latest))) {
      // A replacement has no usable prefix in the old job. Start it immediately.
      if (worker) worker.latest = null;
      worker = { latest: null, running: false };
      ref.current = worker;
    }
    worker.latest = markdown;
    // An in-flight prefix can still be shown as new text arrives. Skip queued
    // intermediate inputs and parse the latest revision when it finishes.
    if (!worker.running) void parseMarkdownRevisions(worker, setResult);
  }, [error, markdown]);
  return result;
}

function MarkdownDocument({ markdown, sourceState, theme, paddingHorizontal, variant }) {
  const error = variant === 'error';
  const result = useParsedMarkdown(markdown, error);
  const literalKey = error ? markdown : undefined;
  const styles = useMemo(() => (
    paddingHorizontal === undefined ? undefined : { root: { paddingHorizontal } }
  ), [paddingHorizontal]);
  const literal = useMemo(() => error ? errorDocument(markdown) : null, [error, markdown]);
  const parsed = result.document;
  const matchingDocument = parsed && markdown.startsWith(parsed.markdown) ? parsed : null;
  const document = literal ? { markdown, ast: literal } : matchingDocument;
  const failed = !literal && result.failedMarkdown === markdown;
  const selection = useMarkdownSelection(!failed && document ? literalKey : null);

  if (failed) {
    return <InitialScrollContent><Text style={styles?.root}>Could not parse Markdown.</Text></InitialScrollContent>;
  }
  // The renderer registers its selection handle on mount, so each literal revision needs a new mount.
  return <InitialScrollContent>
    {document ? <SupramarkRenderer key={literalKey} markdown={document.markdown} ast={document.ast}
      sourceState={document.markdown === markdown ? sourceState : 'streaming'}
      config={config} theme={theme} selection={selection} styles={styles}
      containerRenderers={containerRenderers} /> : null}
  </InitialScrollContent>;
}

export function Supramark({ markdown, sourceState = 'streaming', theme, paddingHorizontal, variant }) {
  if (typeof markdown !== 'string' || (variant !== 'error' && markdown.length > 64 * 1024)) {
    return <Text>Invalid Markdown source.</Text>;
  }
  if (sourceState !== 'streaming' && sourceState !== 'complete') {
    return <Text>Invalid Markdown source state.</Text>;
  }
  if (paddingHorizontal !== undefined && (!Number.isFinite(paddingHorizontal) || paddingHorizontal < 0)) {
    return <Text>Invalid Markdown padding.</Text>;
  }
  if (variant !== undefined && variant !== 'error') {
    return <Text>Invalid Markdown variant.</Text>;
  }
  return <MarkdownDocument key={variant} markdown={markdown} sourceState={sourceState}
    theme={theme === 'dark' ? 'dark' : 'light'} paddingHorizontal={paddingHorizontal} variant={variant} />;
}
