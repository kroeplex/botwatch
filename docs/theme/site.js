// Small touches over mdBook's own script. Every page reads fully without them.

// Set commands apart from their output in `console` blocks, and copy only the commands.
for (const block of document.querySelectorAll("code.language-console")) {
    const lines = block.textContent.replace(/\n$/, "").split("\n");
    let continued = false;
    let heredocEnd = null;
    block.replaceChildren(...lines.flatMap((line, index) => {
        const isPrompt = line.startsWith("$ ");
        const isCommand = isPrompt || continued;
        const heredoc = isPrompt && line.match(/<<\s*'?(\w+)'?/);
        if (heredoc) heredocEnd = heredoc[1];
        else if (line === heredocEnd) heredocEnd = null;
        const parts = [];
        if (isPrompt) {
            const prompt = document.createElement("span");
            prompt.className = "prompt";
            prompt.textContent = "$ ";
            parts.push(prompt);
        }
        const text = document.createElement("span");
        text.className = isCommand ? "command" : "output";
        text.textContent = isPrompt ? line.slice(2) : line;
        parts.push(text);
        if (index < lines.length - 1) parts.push("\n");
        continued = isCommand && (heredocEnd !== null || /[\\|]$/.test(line));
        return parts;
    }));
}

// Copy a `console` block's commands without the prompts and output.
document.addEventListener("click", (event) => {
    const button = event.target.closest(".clip-button");
    const block = button?.closest("pre")?.querySelector("code.language-console");
    if (!block || !navigator.clipboard) return;
    event.stopPropagation();
    const commands = [...block.querySelectorAll(".command")].map((line) => line.textContent);
    navigator.clipboard.writeText(commands.join("\n")).then(() => {
        button.classList.add("tooltipped");
        button.firstChild.innerText = "Copied!";
        setTimeout(() => {
            button.classList.remove("tooltipped");
            button.firstChild.innerText = "";
        }, 1200);
    });
}, true);

// In a narrow table, let a long name break after a dot, a slash or an underscore.
for (const code of document.querySelectorAll("td code")) {
    code.innerHTML = code.innerHTML.replace(/[._/](?=\w)(?![^<]*>)/g, "$&<wbr>");
}

// Name the pages that the arrows at the end of a page lead to.
const chapters = [...document.querySelectorAll("#mdbook-sidebar .chapter a")];
for (const arrow of document.querySelectorAll(".mobile-nav-chapters")) {
    const name = chapters.find((chapter) => chapter.href === arrow.href)?.textContent;
    if (name) {
        arrow.append(name);
        arrow.setAttribute("aria-label", `${arrow.rel.startsWith("prev") ? "Previous" : "Next"}: ${name}`);
    }
}

// On a phone, the menu covers most of the page. Escape or a tap beside it closes it.
const menuButton = document.getElementById("mdbook-sidebar-toggle");
function closeMenu(event) {
    const isOpen = document.getElementById("mdbook-sidebar-toggle-anchor").checked;
    if (!isOpen || !matchMedia("(max-width: 620px)").matches || menuButton.contains(event.target)) return;
    event.preventDefault();
    menuButton.click();
}
document.querySelector(".page").addEventListener("click", closeMenu, true);
document.addEventListener("keydown", (event) => { if (event.key === "Escape") closeMenu(event); });

// The search index holds `botwatch.source_down` as one word, and finds a word only by how it
// starts. So as the index loads, make what follows the dot a word of its own too.
const loadWords = elasticlunr.InvertedIndex.load;
elasticlunr.InvertedIndex.load = function (saved) {
    const index = loadWords.call(this, saved);
    const letters = Object.keys(index.root).filter((key) => key.length === 1);
    const words = letters.flatMap((letter) => index.expandToken(letter));
    for (const word of words) {
        const name = word.match(/\.(\w+_\w+)$/)?.[1];
        for (const [ref, { tf }] of name ? Object.entries(index.getDocs(word)) : []) {
            index.addToken(name, { ref, tf: tf + index.getTermFrequency(name, ref) });
        }
    }
    return index;
};
