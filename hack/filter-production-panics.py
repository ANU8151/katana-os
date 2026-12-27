"""Filter ripgrep candidates by Rust item scope, including inline test modules."""
import re
import sys
from pathlib import Path

# Mask literals and comments before balancing braces. Preserve source line numbers.
literal = re.compile(r'//[^\n]*|/\*.*?\*/|(?:b|c)?r(\#*)".*?"\1|"(?:\\.|[^"\\])*"|\x27(?:\\.|[^\x27\\])\x27', re.S)
test_item = re.compile(r'#\s*\[\s*(?:cfg\s*\(\s*test\s*\)|(?:tokio::)?test(?:\([^]]*\))?)\s*\]')
panic_site = re.compile(r'\b(?:unwrap|expect)\s*\(|\b(?:panic|unreachable|todo|unimplemented)\s*!')


def production_lines(path):
    source = Path(path).read_text()
    code = literal.sub(lambda m: " " * len(m[0]), source)
    for attr in test_item.finditer(code):
        if code[attr.start()] == " ":  # Already inside a test module.
            continue
        # Only remove the annotated item, never the remainder of the file.
        depth = 0
        for pos in range(attr.end(), len(code)):
            token = code[pos]
            if token == "{":
                depth += 1
            elif token == "}":
                depth -= 1
            if (token == ";" or token == "}") and depth == 0:
                code = code[:attr.start()] + " " * (pos + 1 - attr.start()) + code[pos + 1:]
                break
        else:
            raise ValueError(f"unable to identify test item in {path}")
    return {source.count("\n", 0, m.start()) + 1 for m in panic_site.finditer(code)}


failed = False
files = {}
for line in sys.stdin:
    path, number, _ = line.split(":", 2)
    if path not in files:
        files[path] = production_lines(path)
    if int(number) in files[path]:
        print(line, end="", file=sys.stderr)
        failed = True
if failed:
    sys.exit("production panic hardening check failed")
