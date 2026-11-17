fn main() {
    embuild::espidf::sysenv::output();

    // Bosch's libalgobsec.a lands at the very end of the link line, after the
    // C math library, so its expf/logf/powf calls go unresolved unless libm is
    // listed again after it. On the ESP32, libm's float functions in turn use
    // the hardware square root from libgcc, so libgcc must follow libm.
    println!("cargo:rustc-link-arg=-lm");
    println!("cargo:rustc-link-arg=-lgcc");
}
