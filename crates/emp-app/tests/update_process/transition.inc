&[
    (Module::Decision, b"", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", "0.10.8-beta"),
    (Module::Gateway, br#"#!/bin/sh
printf '%s\n' '{"module":"gateway","version":"0.14.3","module_version":"0.10.8-beta","protocol":1,"host_api":2}'
while read -r command; do
    printf '%s\n' '{"value":"fixture panel","error":null}'
done
"#, "a0c0d0b2d3722effc5498d2850f7a6007016624f0d6d9c663f71217286e75208", "0.10.8-beta"),
    (Module::Aggregate, b"", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", "0.10.8-beta"),
]
