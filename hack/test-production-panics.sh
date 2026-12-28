#!/bin/sh
set -eu

root="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
dir="$(mktemp -d)"
trap 'rm -rf "$dir"' EXIT
mkdir -p "$dir/bin"
cd "$dir"
for crate in init api network trustd runtime loader; do
    mkdir -p "crates/katana-$crate/src"
done
gate="$root/hack/check-production-panics.sh"
loader=crates/katana-loader/src/main.rs

# Each rejection starts from a passing tree. Require the exact location so
# an unrelated failure or an earlier finding cannot make a negative test pass.
reject() {
    if sh "$gate" "$dir" >out 2>&1; then
        echo "missed $1" >&2
        exit 1
    fi
    if ! grep -Fq "$1" out; then
        cat out >&2
        exit 1
    fi
}

cat > "$loader" <<'RS'
// .unwrap() and panic!("documentation")
/* outer /* nested */ unreachable!() { */
fn main() {
    let _ = br##" " } /* panic!() */ #[cfg(test)] "##;
    let _ = "escaped \" .expect()";
    let _ = b'}';
    let _ = v.unwrap_or_default();
}
#[cfg(test)]
mod inline {
    fn helper() { v.unwrap(); }
    #[test] fn check() { panic!(); }
}
#[cfg(all(unix, test))]
#[allow(dead_code)]
const EXAMPLE: [usize; 1] = [v.expect("example")];
#[tokio::test(flavor = "current_thread")]
async fn asynchronous() { unreachable!(); }
#[cfg(test)] mod tests;
mod nested { #[cfg(test)] mod helper; }
#[cfg(test)] #[path = "stubs.rs"] mod test_stubs;
fn expect(value: u8) -> u8 { value }
fn generic<'a>(value: &'a str) -> &'a str { value }
RS
printf 'fn fixture() { panic!(); }\n' > crates/katana-loader/src/stubs.rs
mkdir -p crates/katana-loader/src/nested
printf 'fn helper() { unreachable!(); }\n' > crates/katana-loader/src/nested/helper.rs
printf 'fn helper() { v.unwrap(); }\n' > crates/katana-loader/src/tests.rs
sh "$gate" "$dir" >/dev/null

printf '#[cfg(not(test))] mod tests;\n' >> "$loader"
reject 'crates/katana-loader/src/tests.rs:1:fn helper()'
printf 'fn safe() {}\n' > crates/katana-loader/src/tests.rs

for crate in loader init api network trustd runtime; do
    file="crates/katana-$crate/src/after.rs"
    printf '#[cfg(test)] mod tests { fn helper() { v.unwrap(); } }\nfn production() { v.unwrap(); }\n' > "$file"
    reject "$file:2:fn production()"
    rm "$file"
done

file='crates/katana-init/src/production: boot.rs'
for special in 'tests.rs' 'parser_tests.rs' 'tests/production.rs'; do
    source="crates/katana-init/src/$special"
    mkdir -p "$(dirname "$source")"
    printf 'fn used_at_boot() { panic!("live"); }\n' > "$source"
    reject "$source:1:fn used_at_boot"
    rm "$source"
done
printf '*.rs\n' > .ignore
for site in 'v.unwrap' 'v.expect' 'v.unwrap_err' 'v.expect_err' 'Result::unwrap' \
            'panic!' 'std::unreachable!' 'todo!' 'unimplemented!' 'assert!' 'assert_eq!' 'assert_ne!'; do
    printf '#[cfg(test)] fn helper() { v.unwrap(); }\nfn production() {\n    %s\n    /* comment */ ();\n}\n' "$site" > "$file"
    reject "$file:3:    $site"
done
printf '#[cfg(not(test))] fn normal() { panic!("live"); }\n' > "$file"
reject "$file:1:#[cfg(not(test))]"
printf '#[cfg(any(test, unix))] fn normal() { v.unwrap(); }\n' > "$file"
reject "$file:1:#[cfg(any(test, unix))]"
printf '#[cfg(test)] fn helper() {} fn production() { panic!("live"); }\n' > "$file"
reject 'fn production()'
printf 'fn main() { emit!(v.unwrap()); }\n' > "$file"
reject 'emit!(v.unwrap())'
printf 'fn broken() { /* unclosed\n' > "$file"
reject "$file:"
rm "$file"
sh "$gate" "$dir" >/dev/null

printf '#!/bin/sh\necho "checker failed" >&2\nexit 2\n' >bin/cargo
chmod +x bin/cargo
PATH="$dir/bin:$PATH" reject 'checker failed'
rm bin/cargo
printf '#!/bin/sh\nexit 2\n' >bin/rg
chmod +x bin/rg
PATH="$dir/bin:$PATH" reject 'rg exit 2'
