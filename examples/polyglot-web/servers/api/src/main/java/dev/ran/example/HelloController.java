package dev.ran.example;

import java.util.Map;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.RestController;

/** Edit the message while `ran` runs: ran recompiles, devtools restarts the app in place. */
@RestController
public class HelloController {
    @GetMapping("/hello")
    public Map<String, String> hello() {
        return Map.of("message", "hello from spring");
    }
}
