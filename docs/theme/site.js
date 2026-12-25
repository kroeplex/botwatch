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
        continued = isCommand && (heredocEnd !== null || line.endsWith("\\"));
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
