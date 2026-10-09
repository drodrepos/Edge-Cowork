import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";

/**
 * A skill's guidance as formatted text. Everything the model would read
 * is shown: text in angle brackets stays as written, and a link shows
 * its words without being a link, since there is nowhere here for a
 * click to go.
 */
export function SkillGuide({ text }: { text: string }) {
  return (
    <ReactMarkdown
      remarkPlugins={[remarkGfm]}
      components={{ a: ({ children }) => <span>{children}</span> }}
    >
      {text}
    </ReactMarkdown>
  );
}
