use vergen_gitcl::{Emitter, Gitcl};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    Emitter::default()
        .default_on_error()
        .add_instructions(&Gitcl::all_git())?
        .emit()?;
    Ok(())
}
