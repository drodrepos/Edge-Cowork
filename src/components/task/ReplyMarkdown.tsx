import type { ComponentProps } from "react";
import ReactMarkdown, {
  defaultUrlTransform,
  type ExtraProps,
  type UrlTransform,
} from "react-markdown";
import remarkBreaks from "remark-breaks";
import remarkGfm from "remark-gfm";

function Link({ node: _, href, ...rest }: ComponentProps<"a"> & ExtraProps) {
  if (href?.startsWith("#")) return <a {...rest} href={href} />;
  if (href && /^https?:/i.test(href)) {
    return <a {...rest} href={href} title={href} />;
  }
  return <span title={href || undefined}>{rest.children}</span>;
}

const keepLinkAddresses: UrlTransform = (url, _key, node) =>
  node.tagName === "a" ? url : defaultUrlTransform(url);

export function ReplyMarkdown({ text }: { text: string }) {
  return (
    <ReactMarkdown
      remarkPlugins={[remarkGfm, remarkBreaks]}
      components={{ a: Link }}
      urlTransform={keepLinkAddresses}
      skipHtml
    >
      {text}
    </ReactMarkdown>
  );
}
