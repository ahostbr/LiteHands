import { copyFileSync, mkdirSync } from "node:fs";

mkdirSync("dist", { recursive: true });
copyFileSync("index.html", "dist/index.html");
copyFileSync("src/styles.css", "dist/styles.css");
// The About dialog's icon: the app icon's 256 px tile.
copyFileSync("src-tauri/icons/128x128@2x.png", "dist/icon.png");
console.log("assets copied to dist/");