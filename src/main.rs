fn main() {
    Subsystem_for_Arxumbra::Entry_point(|| {
        #[cfg(feature = "Compositor")]
        Subsystem_for_Arxumbra::Add_extensions(Subsystem_for_Arxumbra::Compositor);
    });
}
