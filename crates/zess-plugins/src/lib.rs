pub mod builtin;

#[cfg(test)]
struct TestHost;

#[cfg(test)]
impl zess_plugin::PluginHost for TestHost {
    fn save_workspace_document(&mut self, _path: &str) -> anyhow::Result<()> {
        // The plugin fixtures have files on disk and no open documents.
        Ok(())
    }
}
