# A login shell gets the environment commands get. See /etc/enclo/env.
if [ -r /etc/enclo/env ]; then
    while IFS= read -r line; do
        case $line in
            '' | '#'*) ;;
            *=*) export "$line" ;;
        esac
    done </etc/enclo/env
fi
