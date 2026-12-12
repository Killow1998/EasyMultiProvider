use emp_modules::Module;

pub(in crate::modules) fn factory(module: Module) -> Option<&'static str> {
    match module {
        Module::Decision => Some("createDecisionSettings"),
        Module::Gateway => Some("createGatewaySettings"),
        Module::Aggregate => Some("createAggregateSettings"),
        Module::Aero => Some("createAeroSettings"),
        Module::Team => None,
    }
}
