import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";
import path from "node:path";
import { defineConfig, type Plugin } from "vite";

const dictionaryId = /\/(i18n-(?:en|zh-tw))\.ts(\?plain-head)?$/;

// Rollup 在 ESTree 节点上额外提供源文件偏移量。
function sourceOffset(node: object) {
  if ("start" in node && typeof node.start === "number") return node.start;
  throw new Error("词典节点缺少源文件偏移量");
}

// 编辑、扫描、注入组装仍共用完整词典。生产构建把普通词条的前半段放到
// 独立模块，Vite 会在选用相应语言时并行预加载它和剩余词条。
function splitDictionaries(): Plugin {
  return {
    name: "split-dictionaries",
    apply: "build",
    enforce: "post",
    transform(code, id) {
      const match = dictionaryId.exec(id);
      if (!match) return;
      for (const node of this.parse(code).body) {
        if (node.type !== "ExportNamedDeclaration" || node.declaration?.type !== "VariableDeclaration") continue;
        const entry = node.declaration.declarations[0];
        if (entry.id.type !== "Identifier" || !["EN_PLAIN", "TW_PLAIN"].includes(entry.id.name)) continue;
        const plain = entry.init;
        if (plain?.type !== "ObjectExpression" || plain.properties.length < 2) break;
        const start = sourceOffset(plain);
        const middle = sourceOffset(plain.properties[Math.floor(plain.properties.length / 2)]);
        if (match[2]) return "export default " + code.slice(start, middle) + "};";
        const head = 'import plainHead from "./' + match[1] + '.ts?plain-head";\n';
        return head + code.slice(0, start) + "{...plainHead, " + code.slice(middle);
      }
      this.error("找不到普通词条对象：" + id);
    },
  };
}

export default defineConfig({
  plugins: [react(), tailwindcss(), splitDictionaries()],
  resolve: {
    alias: {
      "@": path.resolve(__dirname, "./src"),
    },
  },
  build: {
    // 显式钉住构建目标（#2753）：macOS 上用的是系统自带的 WebKit，最低支持的 macOS 12 出厂是 15.0 版，
    // 旧 Intel Mac 常年停在 15.x。不写的话跟着 Vite 默认值走，升级 Vite 后默认目标会抬高到更新的浏览器基线。
    // safari14 是能落到的最低一档：代码里有 BigInt（模型窗口换算），14 以下没有 BigInt，降语法也救不回来。
    // 运行时 API（Object.hasOwn、Array.prototype.at、<dialog>）构建降不了，在 src/legacy-webkit.ts 里兜底；
    // 正则后行断言也降不了，源码里不要用（legacy-webkit.test.ts 守着）。
    target: ["es2020", "safari14", "chrome87", "edge88", "firefox78"],
    cssTarget: ["safari14", "chrome87", "edge88", "firefox78"],
    rollupOptions: {
      output: {
        manualChunks(id) {
          const match = dictionaryId.exec(id);
          if (match?.[2]) return match[1] + "-plain";
        },
      },
    },
  },
  server: {
    host: "127.0.0.1",
    port: 1420,
    strictPort: true,
  },
});
