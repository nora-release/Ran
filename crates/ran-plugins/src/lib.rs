mod command;
mod options;
mod rust_hotswap;
mod swift_cli;
mod xcode_macos;

pub use command::CommandPlugin;
pub use rust_hotswap::RustHotswapPlugin;
pub use swift_cli::SwiftCliPlugin;
pub use xcode_macos::XcodeMacosPlugin;

use ran_core::PluginRegistry;

/// Registers all first-party built-in plugins into `registry`.
pub fn register_builtin_plugins(registry: &mut PluginRegistry) {
    registry.register(CommandPlugin);
    registry.register(RustHotswapPlugin);
    registry.register(XcodeMacosPlugin);
    registry.register(SwiftCliPlugin);
}
