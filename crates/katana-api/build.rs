#[path = "../../build/build-metadata.rs"]
mod build_metadata;

fn main() {
    build_metadata::emit();
}
