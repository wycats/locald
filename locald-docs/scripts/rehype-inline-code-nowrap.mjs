// @ts-check

const MAX_NOWRAP_LENGTH = 34;
const NOWRAP_CLASS = "inline-code-nowrap";

function extractText(node) {
  if (!node) return "";
  if (node.type === "text" || node.type === "raw") {
    return typeof node.value === "string" ? node.value : "";
  }
  if (Array.isArray(node.children)) {
    return node.children.map(extractText).join("");
  }
  return "";
}

function addClassToElement(node, className) {
  node.properties = node.properties || {};
  const existing = node.properties.className;
  if (Array.isArray(existing)) {
    if (!existing.includes(className)) existing.push(className);
  } else if (typeof existing === "string") {
    const tokens = existing.split(/\s+/).filter(Boolean);
    if (!tokens.includes(className)) tokens.push(className);
    node.properties.className = tokens;
  } else {
    node.properties.className = [className];
  }
}

function addClassToMdxJsx(node, className) {
  node.attributes = Array.isArray(node.attributes) ? node.attributes : [];
  const existing = node.attributes.find(
    (attr) =>
      attr &&
      attr.type === "mdxJsxAttribute" &&
      (attr.name === "class" || attr.name === "className")
  );
  if (existing && typeof existing.value === "string") {
    const tokens = existing.value.split(/\s+/).filter(Boolean);
    if (!tokens.includes(className)) tokens.push(className);
    existing.value = tokens.join(" ");
  } else if (!existing) {
    node.attributes.push({
      type: "mdxJsxAttribute",
      name: "class",
      value: className,
    });
  }
}

function isShortInlineCode(node) {
  const text = extractText(node).trim();
  return text.length > 0 && text.length <= MAX_NOWRAP_LENGTH && !text.includes("\n");
}

function visit(node, insidePre) {
  if (!node || typeof node !== "object") return;

  const isPre =
    (node.type === "element" && node.tagName === "pre") ||
    ((node.type === "mdxJsxFlowElement" || node.type === "mdxJsxTextElement") &&
      node.name === "pre");

  if (!insidePre) {
    if (node.type === "element" && node.tagName === "code" && isShortInlineCode(node)) {
      addClassToElement(node, NOWRAP_CLASS);
    } else if (
      (node.type === "mdxJsxTextElement" || node.type === "mdxJsxFlowElement") &&
      node.name === "code" &&
      isShortInlineCode(node)
    ) {
      addClassToMdxJsx(node, NOWRAP_CLASS);
    }
  }

  if (Array.isArray(node.children)) {
    const nextInsidePre = insidePre || isPre;
    for (const child of node.children) {
      visit(child, nextInsidePre);
    }
  }
}

/**
 * Rehype plugin that marks short inline <code> elements (both Markdown and MDX JSX)
 * so CSS can keep them intact on one line without causing overflow on long snippets.
 */
export function rehypeInlineCodeNowrap() {
  return (tree) => {
    visit(tree, false);
  };
}
