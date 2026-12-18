Java has no build file here: `run_tour.py` compiles `Tour.java` with `javac` against `sdks/java/target/classes` and the
dependency classpath of `sdks/java/pom.xml` (built with Maven), and runs it with `--enable-native-access=ALL-UNNAMED`.
