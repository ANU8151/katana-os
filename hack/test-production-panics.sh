#!/bin/sh
set -eu
root="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
dir="$(mktemp -d)"
trap 'rm -rf "$dir"' EXIT
mkdir -p "$dir/hack" "$dir/bin"
cp "$root/hack/check-production-panics.sh" "$root/hack/filter-production-panics.py" "$dir/hack/"
cd "$dir"
for crate in init api network trustd runtime loader; do
    mkdir -p "crates/katana-$crate/src"
done
file=crates/katana-loader/src/main.rs
cat > "$file" <<'RS'
#[cfg(test)]
mod tests {
    #[test]
    fn example() { let _ = Some("}").unwrap(); }
}
fn main() {}
RS
gate=hack/check-production-panics.sh
sh "$gate" >/dev/null
for site in 'v.expect("missing")' 'panic!("failed")' 'unreachable!()'; do
    printf 'fn after_tests() { %s; }\n' "$site" >> "$file"
    if sh "$gate" >out 2>&1; then echo "missed $site" >&2; exit 1; fi
    grep -Fq "$site" out
done
printf '#!/bin/sh\nexit 2\n' > bin/rg
chmod +x bin/rg
if PATH="$dir/bin:$PATH" sh "$gate" >out 2>&1; then
    echo "scanner error incorrectly accepted" >&2
    exit 1
fi
grep -q 'rg exit 2' out
