mod command;
mod demo;
mod docs;

pub(crate) use command::{
    AppleCommand, copy_dir_all, ios_deployment_target, require_local_framework, run,
    set_simulator_bindgen_args,
};
