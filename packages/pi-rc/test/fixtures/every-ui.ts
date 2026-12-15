// A pi extension that uses every piece of interface pi offers extensions, for
// checking that Pi Desktop mirrors them. `/ui <part>` shows one part.
import { Box, Editor, SelectList, Text } from "@earendil-works/pi-tui";

const listTheme = (t: any) => ({
  selectedPrefix: (s: string) => t.fg("accent", s),
  selectedText: (s: string) => t.fg("accent", s),
  description: (s: string) => t.fg("muted", s),
  scrollInfo: (s: string) => t.fg("dim", s),
  noMatch: (s: string) => t.fg("warning", s),
});

const FRUIT = ["apple", "banana", "cherry"].map((v) => ({ value: v, label: v, description: `a ${v}` }));

export default function (pi: any) {
  pi.registerMessageRenderer?.("card", (m: any, _o: any, theme: any) => {
    const box = new Box(1, 0, (s: string) => theme.bg("customMessageBg", s));
    box.addChild(new Text(theme.fg("accent", `CARD ${m.content}`), 0, 0));
    return box;
  });
  pi.registerShortcut?.("ctrl+alt+g", {
    description: "Say the shortcut arrived",
    handler: (ctx: any) => ctx.ui.notify("shortcut arrived", "info"),
  });

  const parts: Record<string, (ctx: any) => unknown> = {
    select: async (ctx) => ctx.ui.notify(`picked ${await ctx.ui.select("Pick a color", ["red", "green", "blue"])}`),
    confirm: async (ctx) => ctx.ui.notify(`confirmed ${await ctx.ui.confirm("Delete it?", "This can't be undone")}`),
    input: async (ctx) => ctx.ui.notify(`typed ${await ctx.ui.input("Your name", "e.g. Ada")}`),
    editor: async (ctx) => ctx.ui.notify(`wrote ${JSON.stringify(await ctx.ui.editor("Edit the plan", "one\ntwo"))}`),
    custom: async (ctx) => {
      const v = await ctx.ui.custom((_tui: any, theme: any, _k: any, done: any) => {
        const list = new SelectList(FRUIT, 5, listTheme(theme));
        list.onSelect = (i: any) => done(i.value);
        list.onCancel = () => done(undefined);
        return list;
      });
      ctx.ui.notify(`custom ${v}`);
    },
    overlay: async (ctx) => {
      const v = await ctx.ui.custom(
        (_tui: any, theme: any, _k: any, done: any) => {
          const list = new SelectList(FRUIT, 5, listTheme(theme));
          list.onSelect = (i: any) => done(i.value);
          list.onCancel = () => done(undefined);
          const box = new Box(1, 1, (s: string) => theme.bg("selectedBg", s));
          box.addChild(new Text(theme.bold("An overlay"), 0, 0));
          box.addChild(list);
          return Object.assign(box, { handleInput: (d: string) => list.handleInput(d) });
        },
        { overlay: true, overlayOptions: { width: 40, anchor: "center" } },
      );
      ctx.ui.notify(`overlay ${v}`);
    },
    widgets: (ctx) => {
      ctx.ui.setWidget("plan", ["▶ 1. Read the code", "  2. Change it"]);
      ctx.ui.setWidget("tests", (_t: any, theme: any) => new Text(theme.fg("success", "● tests pass"), 0, 0), { placement: "belowEditor" });
    },
    status: (ctx) => ctx.ui.setStatus("mode", ctx.ui.theme.fg("accent", "PLAN MODE")),
    footer: (ctx) => ctx.ui.setFooter((_t: any, theme: any) => new Text(theme.fg("warning", "custom footer"), 0, 0)),
    header: (ctx) => ctx.ui.setHeader((_t: any, theme: any) => new Text(theme.fg("accent", "custom header"), 0, 0)),
    working: async (ctx) => {
      ctx.ui.setWorkingMessage("Reticulating splines");
      ctx.ui.notify("working message set");
    },
    component: (ctx) =>
      ctx.ui.setEditorComponent((tui: any, theme: any) => {
        const editor = new Editor(tui, theme);
        const render = editor.render.bind(editor);
        editor.render = (w: number) => [...render(w), " custom editor"];
        return editor;
      }),
    prefill: (ctx) => ctx.ui.setEditorText("text from an extension"),
    complete: (ctx) =>
      ctx.ui.addAutocompleteProvider((inner: any) => ({
        ...inner,
        triggerCharacters: ["#"],
        getSuggestions: async (lines: string[], line: number, col: number, o: any) => {
          const m = /#(\w*)$/.exec(lines[line].slice(0, col));
          if (!m) return inner.getSuggestions(lines, line, col, o);
          return { prefix: m[0], items: [{ value: "#42", label: "#42", description: "An issue" }] };
        },
        applyCompletion: (...a: any[]) => inner.applyCompletion(...a),
      })),
    message: () => pi.sendMessage({ customType: "card", content: "from an extension", display: true }),
    clear: (ctx) => {
      ctx.ui.setWidget("plan", undefined);
      ctx.ui.setWidget("tests", undefined);
      ctx.ui.setStatus("mode", undefined);
      ctx.ui.setFooter(undefined);
      ctx.ui.setHeader(undefined);
      ctx.ui.setEditorComponent(undefined);
    },
  };

  pi.registerCommand("ui", {
    description: "Show one part of pi's interface",
    getArgumentCompletions: (prefix: string) =>
      Object.keys(parts)
        .filter((p) => p.startsWith(prefix))
        .map((p) => ({ value: p, label: p, description: `Show ${p}` })),
    handler: async (args: string, ctx: any) => {
      const part = parts[args.trim()];
      if (!part) return ctx.ui.notify(`no part ${args}`, "warning");
      await part(ctx);
    },
  });
}
