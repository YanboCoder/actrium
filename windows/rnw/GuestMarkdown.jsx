import React from 'react';
import { ScrollView, Text, View } from 'react-native';
import MarkdownIt from 'markdown-it';

const parser = new MarkdownIt({ html: false, linkify: false });

function tree(tokens) {
  const root = [];
  const stack = [root];
  for (const token of tokens) {
    if (token.nesting === -1) {
      stack.pop();
      continue;
    }
    const node = { token, children: token.children ? tree(token.children) : [] };
    stack[stack.length - 1].push(node);
    if (token.nesting === 1) stack.push(node.children);
  }
  return root;
}

function inline(nodes, colors) {
  return nodes.map(({ token, children }, key) => {
    switch (token.type) {
      case 'hardbreak': return '\n';
      case 'softbreak': return ' ';
      case 'image': return token.content;
      case 'code_inline':
        return <Text key={key} style={{ fontFamily: 'Consolas', backgroundColor: colors.code }}>{token.content}</Text>;
      case 'strong_open': return <Text key={key} style={{ fontWeight: '700' }}>{inline(children, colors)}</Text>;
      case 'em_open': return <Text key={key} style={{ fontStyle: 'italic' }}>{inline(children, colors)}</Text>;
      case 's_open': return <Text key={key} style={{ textDecorationLine: 'line-through' }}>{inline(children, colors)}</Text>;
      case 'link_open': return <Text key={key} style={{ color: colors.link }}>{inline(children, colors)}</Text>;
      default: return token.content;
    }
  });
}

function blocks(nodes, colors) {
  return nodes.map(({ token, children }, key) => {
    const base = { color: colors.text, fontSize: 15 };
    switch (token.type) {
      case 'inline': return <Text key={key} selectable style={base}>{inline(children, colors)}</Text>;
      case 'heading_open': {
        const level = Number(token.tag.slice(1));
        return <Text key={key} selectable accessibilityRole="header"
          style={{ ...base, fontSize: 26 - level * 2, fontWeight: '700' }}>
          {inline(children[0]?.children ?? [], colors)}
        </Text>;
      }
      case 'paragraph_open': return <View key={key} style={{ marginBottom: 5 }}>{blocks(children, colors)}</View>;
      case 'code_block':
      case 'fence':
        return <ScrollView key={key} horizontal style={{ backgroundColor: colors.code, borderRadius: 5 }}>
          <Text selectable style={{ ...base, padding: 10, fontFamily: 'Consolas' }}>{token.content.trimEnd()}</Text>
        </ScrollView>;
      case 'hr': return <View key={key} style={{ height: 1, backgroundColor: colors.rule }} />;
      case 'blockquote_open':
        return <View key={key} style={{ borderLeftWidth: 3, borderColor: colors.rule, paddingLeft: 10 }}>
          {blocks(children, colors)}
        </View>;
      case 'bullet_list_open':
      case 'ordered_list_open': {
        const start = Number(token.attrGet('start') ?? 1);
        return <View key={key}>{children.map((item, index) =>
          <View key={index} style={{ flexDirection: 'row', gap: 8 }}>
            <Text style={base}>{token.type === 'bullet_list_open' ? '•' : `${start + index}.`}</Text>
            <View style={{ flex: 1 }}>{blocks(item.children, colors)}</View>
          </View>)}</View>;
      }
      case 'tr_open':
        return <View key={key} style={{ flexDirection: 'row', borderBottomWidth: 1, borderColor: colors.rule }}>
          {blocks(children, colors)}
        </View>;
      case 'th_open':
      case 'td_open': return <View key={key} style={{ flex: 1, padding: 4 }}>{blocks(children, colors)}</View>;
      default: return <View key={key}>{blocks(children, colors)}</View>;
    }
  });
}

export function Supramark({ markdown, sourceState = 'streaming', theme, paddingHorizontal, variant }) {
  const valid = typeof markdown === 'string' && markdown.length <= 64 * 1024 &&
    (sourceState === 'streaming' || sourceState === 'complete') &&
    (paddingHorizontal === undefined || (Number.isFinite(paddingHorizontal) && paddingHorizontal >= 0)) &&
    (variant === undefined || variant === 'error');
  const document = React.useMemo(() => valid && !variant ? tree(parser.parse(markdown, {})) : [], [valid, variant, markdown]);
  const colors = theme === 'dark'
    ? { text: '#f5f5f5', code: '#25262a', rule: '#4e5158', link: '#8eb6ff' }
    : { text: '#191a1d', code: '#f0f1f4', rule: '#d3d6dc', link: '#2058ad' };
  if (!valid) return <Text>Invalid Markdown source.</Text>;
  return <View style={{ gap: 5, paddingHorizontal }}>
    {variant === 'error'
      ? <Text selectable style={{ color: colors.text }}>{markdown}</Text>
      : blocks(document, colors)}
  </View>;
}
